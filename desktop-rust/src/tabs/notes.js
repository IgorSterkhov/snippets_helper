import { call } from '../tauri-api.js';
import { showModal } from '../components/modal.js';
import { showToast } from '../components/toast.js';
import { marked } from '../lib/marked.min.js';
import { attachToolbar } from '../components/md-toolbar.js';
import { enhanceMarkdownFigures } from '../components/markdown-figures.js';
import { installWrappedChipDnd } from '../components/wrapped-chip-dnd.js';
import { openShareLinkModal } from '../components/share-link-modal.js';
import { doSync } from '../components/status-bar.js';
import {
  baselineFromDraft,
  baselineFromSnapshot,
  committedSnapshot,
  draftEnvelope,
  draftMatchesIdentity,
  draftMatchesBaseline,
  errorMessage,
  expectedRevision,
  expectedRevisions,
  queueContentRefresh,
  readContentSnapshot,
} from '../content-revisions.js';

let root = null;
let folders = [];
let notes = [];
let pinnedNotes = [];
let pinnedNoteBaselines = new Map();
let selectedFolderId = null;
let editingNote = null; // null = list view, object = editing
let editingNoteBaseline = null;
let editingNoteSourceDraftKey = null;
let noteEditorSession = 0;
let noteNavigationRequest = 0;
let noteSavePromise = null;
let noteConflictMessage = '';
let previewMode = false;
let expandedFolderIds = new Set();
let expandedNoteIdx = null;
let expandMultiplier = 4;
let aiNoteListenerInstalled = false;
let noteContentListenerInstalled = false;
let noteRefreshQueue = { session: -1 };
let activeFolderDrag = null;
let activeFolderPaneResize = null;
let activeFolderContextMenu = null;
let folderPaneWidth = 260;
const NOTE_EDIT_DRAFT_PREFIX = 'note_editor_draft_edit_v1_';
const NOTE_RECOVERY_DRAFT_PREFIX = 'note_editor_draft_recovery_v1_';
const NOTE_NEW_DRAFT_KEY = 'note_editor_draft_new_v1';

const FOLDER_DRAG_START_PX = 5;
const FOLDER_DROP_EDGE_RATIO = 0.28;
const FOLDER_PANE_WIDTH_SETTING_KEY = 'notes.folder_tree_width';
const FOLDER_PANE_DEFAULT_WIDTH = 260;
const FOLDER_PANE_MIN_WIDTH = 200;
const FOLDER_PANE_MAX_WIDTH = 520;

export async function init(container) {
  root = container;
  root.innerHTML = '';
  root.appendChild(buildLayout());
  await loadFolderPaneWidth();

  try {
    const em = await call('get_setting', { key: 'snippet_expand_multiplier' });
    if (em) expandMultiplier = parseInt(em) || 4;
  } catch {}

  installAiNoteListener();
  installNoteContentListener();
  loadFolders();
}

// ── Layout ────────────────────────────────────────────────────

function buildLayout() {
  const wrap = el('div', { class: 'notes-wrap' });

  // Pinned notes chip strip — spans full width above folders + notes.
  const chips = el('div', { class: 'pinned-chips-row empty', id: 'pinned-chips' });
  wrap.appendChild(chips);

  const body = el('div', { class: 'notes-body' });

  // Left panel - folders
  const left = el('div', { class: 'notes-left' });
  const leftHeader = el('div', { class: 'notes-panel-header' });
  leftHeader.appendChild(el('span', { text: 'Folders', class: 'notes-panel-title' }));
  const addFolderBtn = el('button', { text: '+', class: 'btn-small' });
  addFolderBtn.addEventListener('click', () => onAddFolder(null));
  leftHeader.appendChild(addFolderBtn);
  left.appendChild(leftHeader);

  const folderList = el('div', { class: 'notes-folder-list', id: 'folder-list' });
  left.appendChild(folderList);

  // Right panel - notes
  const right = el('div', { class: 'notes-right', id: 'notes-right' });
  right.innerHTML = '<p style="padding:16px;color:var(--text-muted)">Select a folder</p>';

  body.appendChild(left);
  const resizer = el('div', { class: 'notes-folder-resizer', title: 'Resize folders panel' });
  resizer.addEventListener('pointerdown', startFolderPaneResize);
  resizer.addEventListener('dblclick', resetFolderPaneWidth);
  body.appendChild(resizer);
  body.appendChild(right);
  wrap.appendChild(body);

  // Inject scoped styles
  const style = document.createElement('style');
  style.textContent = notesCSS();
  wrap.appendChild(style);

  return wrap;
}

// ── Folder pane resize ─────────────────────────────────────────

function normalizeFolderPaneWidth(raw, fallback = FOLDER_PANE_DEFAULT_WIDTH) {
  if (raw === null || raw === undefined || raw === '') return fallback;
  let value;
  if (typeof raw === 'number') {
    value = raw;
  } else {
    const text = String(raw).trim();
    if (!text || !/^-?\d+(\.\d+)?$/.test(text)) return fallback;
    value = Number(text);
  }
  if (!Number.isFinite(value)) return fallback;
  const rounded = Math.round(value);
  return Math.max(FOLDER_PANE_MIN_WIDTH, Math.min(FOLDER_PANE_MAX_WIDTH, rounded));
}

function applyFolderPaneWidth(width = folderPaneWidth) {
  folderPaneWidth = normalizeFolderPaneWidth(width, FOLDER_PANE_DEFAULT_WIDTH);
  const wrap = root && root.querySelector('.notes-wrap');
  if (wrap) wrap.style.setProperty('--notes-folder-width', `${folderPaneWidth}px`);
}

async function loadFolderPaneWidth() {
  try {
    const raw = await call('get_setting', { key: FOLDER_PANE_WIDTH_SETTING_KEY });
    applyFolderPaneWidth(normalizeFolderPaneWidth(raw, FOLDER_PANE_DEFAULT_WIDTH));
  } catch {
    applyFolderPaneWidth(FOLDER_PANE_DEFAULT_WIDTH);
  }
}

async function persistFolderPaneWidth(width) {
  try {
    await call('set_setting', {
      key: FOLDER_PANE_WIDTH_SETTING_KEY,
      value: String(normalizeFolderPaneWidth(width, FOLDER_PANE_DEFAULT_WIDTH)),
    });
  } catch (err) {
    showToast('Failed to save folder pane width: ' + err, 'error');
  }
}

function startFolderPaneResize(event) {
  if (event.button !== 0) return;
  const handle = event.currentTarget;
  const body = handle.closest('.notes-body');
  const left = body && body.querySelector('.notes-left');
  if (!body || !left) return;

  if (activeFolderPaneResize) finishFolderPaneResize(false);

  const rect = left.getBoundingClientRect();
  activeFolderPaneResize = {
    startX: event.clientX,
    startWidth: rect.width || folderPaneWidth,
    handle,
    body,
    previousBodyCursor: document.body.style.cursor || '',
  };
  handle.classList.add('dragging');
  body.classList.add('folder-resizing');
  document.body.style.cursor = 'col-resize';
  document.addEventListener('pointermove', onFolderPaneResizeMove);
  document.addEventListener('pointerup', onFolderPaneResizeEnd, { once: true });
  document.addEventListener('pointercancel', onFolderPaneResizeCancel, { once: true });
  window.addEventListener('blur', onFolderPaneResizeWindowBlur, { once: true });
  event.preventDefault();
}

function onFolderPaneResizeMove(event) {
  if (!activeFolderPaneResize) return;
  const nextWidth = activeFolderPaneResize.startWidth + event.clientX - activeFolderPaneResize.startX;
  applyFolderPaneWidth(nextWidth);
  event.preventDefault();
}

function onFolderPaneResizeEnd(event) {
  if (event) event.preventDefault();
  finishFolderPaneResize(true);
}

function onFolderPaneResizeCancel(event) {
  if (event) event.preventDefault();
  finishFolderPaneResize(false);
}

function onFolderPaneResizeWindowBlur() {
  finishFolderPaneResize(false);
}

function finishFolderPaneResize(shouldPersist) {
  if (!activeFolderPaneResize) return;
  const { handle, body, previousBodyCursor } = activeFolderPaneResize;
  document.removeEventListener('pointermove', onFolderPaneResizeMove);
  document.removeEventListener('pointerup', onFolderPaneResizeEnd);
  document.removeEventListener('pointercancel', onFolderPaneResizeCancel);
  window.removeEventListener('blur', onFolderPaneResizeWindowBlur);
  handle.classList.remove('dragging');
  body.classList.remove('folder-resizing');
  document.body.style.cursor = previousBodyCursor;
  activeFolderPaneResize = null;
  if (shouldPersist) persistFolderPaneWidth(folderPaneWidth);
}

function resetFolderPaneWidth(event) {
  event.preventDefault();
  folderPaneWidth = FOLDER_PANE_DEFAULT_WIDTH;
  applyFolderPaneWidth(folderPaneWidth);
  persistFolderPaneWidth(folderPaneWidth);
}

async function loadPinnedNotes() {
  try {
    const results = await Promise.all(
      folders.map(f => call('list_notes', { folderId: f.id }).catch(() => []))
    );
    const listedPinned = results
      .flat()
      .filter(n => n && n.is_pinned);
    const snapshots = await Promise.all(
      listedPinned.map(note => readContentSnapshot('note', note))
    );
    pinnedNoteBaselines = new Map(snapshots.map(snapshot => [
      Number(snapshot.model.id),
      baselineFromSnapshot(snapshot),
    ]));
    pinnedNotes = snapshots
      .map(snapshot => snapshot.model)
      .filter(n => n && n.is_pinned)
      .sort((a, b) => (
        (Number(a.pinned_sort_order) || 0) - (Number(b.pinned_sort_order) || 0)
        || String(a.title || '').localeCompare(String(b.title || ''))
      ));
  } catch {
    pinnedNotes = [];
    pinnedNoteBaselines = new Map();
  }
  renderPinnedChips();
}

function renderPinnedChips() {
  const row = root && root.querySelector('#pinned-chips');
  if (!row) return;
  row.innerHTML = '';
  if (!pinnedNotes.length) {
    row.classList.add('empty');
    return;
  }
  row.classList.remove('empty');
  for (const n of pinnedNotes) {
    const chip = document.createElement('button');
    chip.type = 'button';
    chip.className = 'pinned-chip';
    chip.title = n.title || '(untitled)';
    chip.dataset.noteId = String(n.id);
    const icon = el('span', { class: 'pinned-chip-icon' });
    icon.textContent = '📌';
    chip.appendChild(icon);
    chip.appendChild(el('span', { text: n.title || '(untitled)', class: 'pinned-chip-label' }));
    chip.addEventListener('click', (event) => {
      if (chip.dataset.dragSuppressClick === '1') {
        event.preventDefault();
        event.stopPropagation();
        delete chip.dataset.dragSuppressClick;
        return;
      }
      openEditor(n);
    });
    row.appendChild(chip);
  }
  installWrappedChipDnd(row, {
    chipSelector: '.pinned-chip',
    datasetKey: 'noteId',
    placeholderClass: 'notes-chip-dnd-placeholder',
    sourceClass: 'notes-chip-dnd-source',
    onReorder: async (ids) => {
      try {
        const baselines = ids.map(id => pinnedNoteBaselines.get(Number(id)));
        if (baselines.some(baseline => !baseline)) {
          throw new Error('Displayed pinned-note revisions are no longer available');
        }
        await call('reorder_pinned_notes', {
          ids,
          expectedRevisions: expectedRevisions(baselines),
        });
      } catch (err) {
        showToast('Failed to reorder pinned notes: ' + errorMessage(err), 'error');
      } finally {
        await loadPinnedNotes();
      }
    },
  });
}

// ── Folder tree helpers ─────────────────────────────────────────

function buildFolderTree(flatFolders) {
  const map = new Map();
  const roots = [];
  for (const f of flatFolders) {
    map.set(f.id, { ...f, children: [] });
  }
  for (const f of flatFolders) {
    const node = map.get(f.id);
    if (f.parent_id && map.has(f.parent_id)) {
      map.get(f.parent_id).children.push(node);
    } else {
      roots.push(node);
    }
  }
  const sortNodes = (nodes) => {
    nodes.sort((a, b) => (
      (Number(a.sort_order) || 0) - (Number(b.sort_order) || 0)
      || String(a.name || '').localeCompare(String(b.name || ''))
      || Number(a.id) - Number(b.id)
    ));
    for (const node of nodes) sortNodes(node.children);
  };
  sortNodes(roots);
  return { roots, map };
}

function getAllDescendantIds(node) {
  const ids = [];
  for (const child of node.children) {
    ids.push(child.id);
    ids.push(...getAllDescendantIds(child));
  }
  return ids;
}

function getFolderPath(folderId, folderMap) {
  const parts = [];
  let current = folderMap.get(folderId);
  while (current) {
    parts.unshift(current.name);
    current = current.parent_id ? folderMap.get(current.parent_id) : null;
  }
  return parts.join(' / ');
}

// ── Folders ───────────────────────────────────────────────────

async function loadFolders() {
  try {
    folders = await call('list_note_folders');
    renderFolders();
    await loadPinnedNotes();
    if (folders.length && !selectedFolderId) {
      await selectFolder(folders[0].id);
    } else if (selectedFolderId) {
      const still = folders.find(f => f.id === selectedFolderId);
      if (still) {
        if (!editingNote) await loadNotes();
      } else if (folders.length) {
        await selectFolder(folders[0].id);
      }
      else { selectedFolderId = null; renderRightEmpty(); }
    } else {
      renderRightEmpty();
    }
  } catch (e) {
    showToast('Failed to load folders: ' + e, 'error');
  }
}

function renderFolders() {
  const list = root.querySelector('#folder-list');
  if (!list) return;
  closeFolderContextMenu();
  list.innerHTML = '';

  const { roots } = buildFolderTree(folders);

  function renderNode(node, depth) {
    const hasChildren = node.children.length > 0;
    const isExpanded = expandedFolderIds.has(node.id);
    const isActive = node.id === selectedFolderId;

    const item = el('div', {
      class: 'notes-folder-item' + (isActive ? ' active' : ''),
    });
    item.dataset.folderId = String(node.id);
    item.dataset.parentId = node.parent_id == null ? '' : String(node.parent_id);
    item.dataset.depth = String(depth);
    item.style.setProperty('--folder-depth', String(depth));
    item.style.setProperty('--folder-indent', (6 + depth * 18) + 'px');

    const grip = el('button', { text: '\u22EE', class: 'folder-grip', title: 'Drag folder' });
    grip.type = 'button';
    grip.dataset.folderDragHandle = '1';
    item.appendChild(grip);

    // Expand/collapse arrow
    const arrow = el('button', { class: 'folder-arrow' + (hasChildren ? '' : ' invisible') });
    arrow.type = 'button';
    arrow.textContent = isExpanded ? '\u25BC' : '\u25B6';
    if (hasChildren) {
      arrow.classList.add(isExpanded ? 'arrow-expanded' : 'arrow-collapsed');
      arrow.addEventListener('click', (e) => {
        e.stopPropagation();
        if (expandedFolderIds.has(node.id)) {
          expandedFolderIds.delete(node.id);
        } else {
          expandedFolderIds.add(node.id);
        }
        renderFolders();
      });
    }
    item.appendChild(arrow);

    // Folder icon
    const icon = el('span', { class: 'folder-icon' });
    if (hasChildren && isExpanded) {
      icon.textContent = '\uD83D\uDCC2 ';
    } else if (hasChildren) {
      icon.textContent = '\uD83D\uDCC1 ';
    } else {
      icon.textContent = '\uD83D\uDCC4 ';
    }
    item.appendChild(icon);

    // Folder name
    const nameSpan = el('span', { text: node.name, class: 'folder-name' });
    item.appendChild(nameSpan);

    item.addEventListener('click', (event) => {
      if (item.dataset.dragSuppressClick === '1') {
        event.preventDefault();
        event.stopPropagation();
        delete item.dataset.dragSuppressClick;
        return;
      }
      selectFolder(node.id);
    });
    item.addEventListener('contextmenu', (event) => showFolderContextMenu(event, node));
    list.appendChild(item);

    // Render children if expanded
    if (hasChildren && isExpanded) {
      for (const child of node.children) {
        renderNode(child, depth + 1);
      }
    }
  }

  for (const r of roots) {
    renderNode(r, 0);
  }
  installFolderTreeDnd(list);
}

function closeFolderContextMenu() {
  if (activeFolderContextMenu) {
    activeFolderContextMenu.remove();
    activeFolderContextMenu = null;
  }
  document.removeEventListener('click', closeFolderContextMenu);
  document.removeEventListener('keydown', onFolderContextMenuKeydown, true);
  window.removeEventListener('blur', closeFolderContextMenu);
}

function onFolderContextMenuKeydown(event) {
  if (event.key !== 'Escape') return;
  event.preventDefault();
  event.stopPropagation();
  closeFolderContextMenu();
}

function positionFolderContextMenu(menu, event) {
  const margin = 8;
  const rect = menu.getBoundingClientRect();
  const left = Math.min(
    Math.max(margin, event.clientX),
    Math.max(margin, window.innerWidth - rect.width - margin),
  );
  const top = Math.min(
    Math.max(margin, event.clientY),
    Math.max(margin, window.innerHeight - rect.height - margin),
  );
  menu.style.left = `${left}px`;
  menu.style.top = `${top}px`;
}

function addFolderContextMenuButton(menu, label, action, danger = false) {
  const button = document.createElement('button');
  button.type = 'button';
  button.textContent = label;
  if (danger) button.classList.add('danger');
  button.addEventListener('click', async (event) => {
    event.preventDefault();
    event.stopPropagation();
    closeFolderContextMenu();
    await action();
  });
  menu.appendChild(button);
}

function showFolderContextMenu(event, folder) {
  event.preventDefault();
  event.stopPropagation();
  closeFolderContextMenu();

  const menu = document.createElement('div');
  menu.className = 'notes-folder-context-menu';
  menu.addEventListener('click', (e) => e.stopPropagation());
  addFolderContextMenuButton(menu, 'Add sub-folder', () => onAddFolder(folder.id));
  addFolderContextMenuButton(menu, 'Rename', () => onRenameFolder(folder));
  addFolderContextMenuButton(menu, 'Delete', () => onDeleteFolder(folder), true);
  document.body.appendChild(menu);
  activeFolderContextMenu = menu;
  positionFolderContextMenu(menu, event);

  setTimeout(() => {
    document.addEventListener('click', closeFolderContextMenu);
    document.addEventListener('keydown', onFolderContextMenuKeydown, true);
    window.addEventListener('blur', closeFolderContextMenu);
  }, 0);
}

function installFolderTreeDnd(list) {
  list.onpointerdown = (event) => {
    const handle = event.target.closest('[data-folder-drag-handle]');
    if (!handle || event.button !== 0) return;
    const source = handle.closest('.notes-folder-item');
    if (!source) return;

    const startX = event.clientX;
    const startY = event.clientY;
    let started = false;

    const onMove = (moveEvent) => {
      if (!started) {
        const dx = moveEvent.clientX - startX;
        const dy = moveEvent.clientY - startY;
        if (Math.hypot(dx, dy) < FOLDER_DRAG_START_PX) return;
        moveEvent.preventDefault();
        startFolderDrag(source, moveEvent);
        started = !!activeFolderDrag;
      }
      if (started) updateFolderDrag(moveEvent);
    };

    const onUp = async (upEvent) => {
      document.removeEventListener('pointermove', onMove);
      document.removeEventListener('pointerup', onUp);
      if (!started) return;
      upEvent.preventDefault();
      try {
        await commitFolderDrag();
      } finally {
        cleanupFolderDrag();
        source.dataset.dragSuppressClick = '1';
        setTimeout(() => {
          if (source.dataset.dragSuppressClick === '1') delete source.dataset.dragSuppressClick;
        }, 350);
      }
    };

    document.addEventListener('pointermove', onMove);
    document.addEventListener('pointerup', onUp);
  };
}

function startFolderDrag(source, event) {
  const rect = source.getBoundingClientRect();
  const ghost = source.cloneNode(true);
  ghost.classList.add('notes-folder-drag-ghost');
  ghost.style.position = 'fixed';
  ghost.style.left = rect.left + 'px';
  ghost.style.top = rect.top + 'px';
  ghost.style.width = rect.width + 'px';
  ghost.style.pointerEvents = 'none';
  ghost.style.zIndex = '10000';
  for (const child of ghost.querySelectorAll('button')) child.disabled = true;
  document.body.appendChild(ghost);

  const line = document.createElement('div');
  line.className = 'notes-folder-drop-line';
  line.style.display = 'none';

  source.classList.add('folder-drag-source');
  activeFolderDrag = {
    source,
    list: source.closest('#folder-list'),
    ghost,
    line,
    offsetX: event.clientX - rect.left,
    offsetY: event.clientY - rect.top,
    intent: null,
  };
}

function updateFolderDrag(event) {
  if (!activeFolderDrag) return;
  const { ghost } = activeFolderDrag;
  ghost.style.left = (event.clientX - activeFolderDrag.offsetX) + 'px';
  ghost.style.top = (event.clientY - activeFolderDrag.offsetY) + 'px';

  const intent = getFolderDropIntent(event.clientX, event.clientY);
  activeFolderDrag.intent = intent;
  renderFolderDropIntent(intent);
}

function getFolderDropIntent(clientX, clientY) {
  const drag = activeFolderDrag;
  if (!drag || !drag.list) return null;
  const listRect = drag.list.getBoundingClientRect();
  if (clientX < listRect.left || clientX > listRect.right || clientY < listRect.top || clientY > listRect.bottom) {
    return null;
  }

  const under = document.elementFromPoint(clientX, clientY);
  const targetRow = under && under.closest('.notes-folder-item');
  if (!targetRow || !drag.list.contains(targetRow) || targetRow === drag.source) return null;

  const sourceId = Number(drag.source.dataset.folderId);
  const targetId = Number(targetRow.dataset.folderId);
  if (!Number.isFinite(sourceId) || !Number.isFinite(targetId)) return null;
  if (isDescendantFolder(targetId, sourceId)) return null;

  const rowRect = targetRow.getBoundingClientRect();
  const relY = rowRect.height > 0 ? (clientY - rowRect.top) / rowRect.height : 0.5;
  const targetDepth = Number(targetRow.dataset.depth) || 0;
  const targetParentId = targetRow.dataset.parentId ? Number(targetRow.dataset.parentId) : null;

  if (relY < FOLDER_DROP_EDGE_RATIO) {
    return {
      mode: 'before',
      parentId: targetParentId,
      beforeId: targetId,
      lineBefore: targetRow,
      lineDepth: targetDepth,
      highlightRow: null,
    };
  }

  if (relY > 1 - FOLDER_DROP_EDGE_RATIO) {
    const branchEndBefore = nextVisibleRowAfterBranch(targetRow);
    const siblingBeforeId = branchEndBefore
      && Number(branchEndBefore.dataset.depth) === targetDepth
      && (branchEndBefore.dataset.parentId ? Number(branchEndBefore.dataset.parentId) : null) === targetParentId
        ? Number(branchEndBefore.dataset.folderId)
        : null;
    return {
      mode: 'after',
      parentId: targetParentId,
      beforeId: siblingBeforeId,
      lineBefore: branchEndBefore,
      lineDepth: targetDepth,
      highlightRow: null,
    };
  }

  return {
    mode: 'inside',
    parentId: targetId,
    beforeId: null,
    lineBefore: null,
    lineDepth: targetDepth + 1,
    highlightRow: targetRow,
  };
}

function isDescendantFolder(candidateId, ancestorId) {
  let current = folders.find(f => Number(f.id) === Number(candidateId));
  while (current && current.parent_id != null) {
    if (Number(current.parent_id) === Number(ancestorId)) return true;
    current = folders.find(f => Number(f.id) === Number(current.parent_id));
  }
  return false;
}

function nextVisibleRowAfterBranch(row) {
  const depth = Number(row.dataset.depth) || 0;
  let next = row.nextElementSibling;
  while (next && !next.classList.contains('notes-folder-item')) {
    next = next.nextElementSibling;
  }
  while (next && next.classList.contains('notes-folder-item') && (Number(next.dataset.depth) || 0) > depth) {
    next = next.nextElementSibling;
    while (next && !next.classList.contains('notes-folder-item')) {
      next = next.nextElementSibling;
    }
  }
  return next && next.classList.contains('notes-folder-item') ? next : null;
}

function renderFolderDropIntent(intent) {
  if (!activeFolderDrag) return;
  const { list, line } = activeFolderDrag;
  for (const row of list.querySelectorAll('.notes-folder-item.folder-drop-inside')) {
    row.classList.remove('folder-drop-inside');
  }

  if (!intent) {
    if (line.parentElement) line.remove();
    line.style.display = 'none';
    return;
  }

  if (intent.mode === 'inside') {
    if (line.parentElement) line.remove();
    line.style.display = 'none';
    if (intent.highlightRow) intent.highlightRow.classList.add('folder-drop-inside');
    return;
  }

  line.style.display = '';
  line.style.setProperty('--folder-drop-depth', String(Math.max(0, intent.lineDepth || 0)));
  line.style.setProperty('--folder-drop-indent', (28 + Math.max(0, intent.lineDepth || 0) * 18) + 'px');
  moveFolderDropLine(list, line, intent.lineBefore || null);
}

function moveFolderDropLine(list, line, beforeRow) {
  if (line.parentElement === list && line.nextElementSibling === beforeRow) return;

  const tracked = [...list.querySelectorAll('.notes-folder-item'), line].filter(el => el.parentElement === list);
  const oldTops = new Map();
  for (const el of tracked) oldTops.set(el, el.getBoundingClientRect().top);

  list.insertBefore(line, beforeRow);

  for (const el of tracked) {
    if (!el.parentElement) continue;
    const oldTop = oldTops.get(el);
    const newTop = el.getBoundingClientRect().top;
    const delta = oldTop - newTop;
    if (!delta) continue;
    el.style.transition = 'none';
    el.style.transform = `translateY(${delta}px)`;
    void el.offsetHeight;
    el.style.transition = 'transform 160ms ease';
    el.style.transform = '';
  }
}

async function commitFolderDrag() {
  const drag = activeFolderDrag;
  if (!drag || !drag.intent) return;
  const sourceId = Number(drag.source.dataset.folderId);
  const intent = drag.intent;
  if (!Number.isFinite(sourceId)) return;

  await call('move_note_folder', {
    id: sourceId,
    parentId: intent.parentId,
    beforeId: intent.beforeId,
  });
  if (intent.mode === 'inside' && intent.parentId != null) {
    expandedFolderIds.add(intent.parentId);
  }
  await loadFolders();
}

function cleanupFolderDrag() {
  if (!activeFolderDrag) return;
  const { list, source, ghost, line } = activeFolderDrag;
  if (ghost && ghost.parentElement) ghost.remove();
  if (line && line.parentElement) line.remove();
  if (source) source.classList.remove('folder-drag-source');
  if (list) {
    for (const row of list.querySelectorAll('.notes-folder-item')) {
      row.classList.remove('folder-drop-inside');
      row.style.transition = '';
      row.style.transform = '';
    }
  }
  activeFolderDrag = null;
}

async function selectFolder(id) {
  const request = ++noteNavigationRequest;
  const previousEditor = editingNote;
  const previousSession = noteEditorSession;
  const previousSnapshot = previousEditor ? noteEditorSnapshot() : null;
  if (previousEditor && isNoteDirty()) {
    if (!(await confirmDiscardNoteChanges())) return false;
    if (!noteNavigationStillCurrent(request, previousEditor, previousSession, previousSnapshot)) return false;
  }
  let loaded;
  try {
    loaded = await call('list_notes', { folderId: id });
  } catch (err) {
    showToast('Failed to load notes: ' + errorMessage(err), 'error');
    return false;
  }
  if (!noteNavigationStillCurrent(request, previousEditor, previousSession, previousSnapshot)) {
    if (editingNote === previousEditor && noteEditorSession === previousSession) {
      showNoteConflict('Navigation cancelled because this note changed while the folder was loading.');
    }
    return false;
  }
  if (previousEditor) discardCurrentNoteEditorState();
  noteEditorSession += 1;
  selectedFolderId = id;
  notes = loaded;
  previewMode = false;
  expandedNoteIdx = null;
  renderFolders();
  renderNotesList();
  return true;
}

async function onAddFolder(parentId) {
  const { map } = buildFolderTree(folders);

  const body = document.createElement('div');

  // Folder name
  const nameLabel = document.createElement('label');
  nameLabel.style.cssText = 'display:block;margin-bottom:6px;color:var(--text)';
  nameLabel.textContent = 'Folder name';
  body.appendChild(nameLabel);
  const input = document.createElement('input');
  input.style.width = '100%';
  input.placeholder = 'New folder';
  body.appendChild(input);

  // Parent folder dropdown
  const parentLabel = document.createElement('label');
  parentLabel.style.cssText = 'display:block;margin:12px 0 6px 0;color:var(--text)';
  parentLabel.textContent = 'Parent folder';
  body.appendChild(parentLabel);
  const select = document.createElement('select');
  select.style.width = '100%';
  const rootOpt = document.createElement('option');
  rootOpt.value = '';
  rootOpt.textContent = '(Root)';
  select.appendChild(rootOpt);

  for (const f of folders) {
    const opt = document.createElement('option');
    opt.value = String(f.id);
    opt.textContent = getFolderPath(f.id, map);
    if (parentId !== null && f.id === parentId) opt.selected = true;
    select.appendChild(opt);
  }
  body.appendChild(select);

  try {
    await showModal({
      title: 'New Folder',
      body,
      onConfirm: async () => {
        const name = input.value.trim();
        if (!name) throw new Error('Name is required');
        const selParent = select.value ? Number(select.value) : null;
        await call('create_note_folder', { name, sortOrder: folders.length, parentId: selParent });
        // Auto-expand parent so the new folder is visible
        if (selParent) expandedFolderIds.add(selParent);
        showToast('Folder created', 'success');
      },
    });
    await loadFolders();
  } catch (_) { /* cancelled */ }
}

async function onRenameFolder(folder) {
  const { map } = buildFolderTree(folders);

  const body = document.createElement('div');

  // Name
  const nameLabel = document.createElement('label');
  nameLabel.style.cssText = 'display:block;margin-bottom:6px;color:var(--text)';
  nameLabel.textContent = 'Folder name';
  body.appendChild(nameLabel);
  const input = document.createElement('input');
  input.style.width = '100%';
  input.value = folder.name;
  body.appendChild(input);

  // Parent folder dropdown
  const parentLabel = document.createElement('label');
  parentLabel.style.cssText = 'display:block;margin:12px 0 6px 0;color:var(--text)';
  parentLabel.textContent = 'Parent folder';
  body.appendChild(parentLabel);
  const select = document.createElement('select');
  select.style.width = '100%';
  const rootOpt = document.createElement('option');
  rootOpt.value = '';
  rootOpt.textContent = '(Root)';
  if (!folder.parent_id) rootOpt.selected = true;
  select.appendChild(rootOpt);

  // Exclude this folder and its descendants from parent options
  const excludeIds = new Set([folder.id, ...getAllDescendantIds(map.get(folder.id) || { children: [] })]);

  for (const f of folders) {
    if (excludeIds.has(f.id)) continue;
    const opt = document.createElement('option');
    opt.value = String(f.id);
    opt.textContent = getFolderPath(f.id, map);
    if (folder.parent_id && f.id === folder.parent_id) opt.selected = true;
    select.appendChild(opt);
  }
  body.appendChild(select);

  try {
    await showModal({
      title: 'Edit Folder',
      body,
      onConfirm: async () => {
        const name = input.value.trim();
        if (!name) throw new Error('Name is required');
        const selParent = select.value ? Number(select.value) : null;
        await call('update_note_folder', { id: folder.id, name, sortOrder: folder.sort_order, parentId: selParent });
        showToast('Folder updated', 'success');
      },
    });
    await loadFolders();
  } catch (_) { /* cancelled */ }
}

async function onDeleteFolder(folder) {
  try {
    const question = document.createElement('p');
    question.textContent = `Delete folder "${folder.name}" and its notes? Move any subfolders first.`;
    await showModal({
      title: 'Delete Folder',
      body: question,
      onConfirm: async () => {
        await call('delete_note_folder', { id: folder.id });
        showToast('Folder deleted', 'success');
      },
    });
    if (selectedFolderId === folder.id) selectedFolderId = null;
    await loadFolders();
  } catch (_) { /* cancelled */ }
}

// ── Notes list ──────────────────────────────────────────────

async function loadNotes() {
  if (!selectedFolderId) { renderRightEmpty(); return; }
  const folderId = selectedFolderId;
  try {
    const loaded = await call('list_notes', { folderId });
    if (selectedFolderId !== folderId) return false;
    notes = loaded;
    if (!editingNote) renderNotesList();
    return true;
  } catch (e) {
    showToast('Failed to load notes: ' + e, 'error');
    return false;
  }
}

function installAiNoteListener() {
  if (aiNoteListenerInstalled) return;
  aiNoteListenerInstalled = true;
  window.addEventListener('ai:notes-open', async (event) => {
    if (!root) return;
    try {
      await openNoteFromAi(event.detail || {});
    } catch (err) {
      showToast('Failed to open AI note target: ' + err, 'error');
    }
  });
  window.addEventListener('ai:notes-search', async (event) => {
    if (!root) return;
    try {
      const target = await findNoteForAi(event.detail || {});
      if (target) {
        await selectFolder(target.folder_id);
      }
    } catch (err) {
      showToast('Failed to search notes from AI: ' + err, 'error');
    }
  });
  window.addEventListener('view-history:open', async (event) => {
    if (!root) return;
    const detail = event.detail || {};
    if (detail.moduleId !== 'notes') return;
    try {
      await openNoteFromViewHistory(detail);
    } catch (err) {
      showToast('Failed to restore note view: ' + err, 'error');
    }
  });
}

function installNoteContentListener() {
  if (noteContentListenerInstalled) return;
  noteContentListenerInstalled = true;
  const refresh = async (event) => {
    if (!root) return;
    const editor = editingNote;
    const targets = event.detail?.targets;
    const broad = event.detail?.agentSync === true;
    const native = broad || Array.isArray(targets);
    if (!broad && Array.isArray(targets) && !targets.some(target => target.kind === 'note')) return;
    if (editor && native && (!editor.uuid ||
        (!broad && !targets.some(target => target.kind === 'note' && target.uuid === editor.uuid)))) {
      await loadNotes();
      await loadPinnedNotes();
      return;
    }
    if (editor) {
      const session = noteEditorSession;
      if (noteRefreshQueue.session !== session) noteRefreshQueue = { session };
      return queueContentRefresh(noteRefreshQueue, () => refreshEditor(session, native));
    }
    await loadNotes();
    await loadPinnedNotes();
  };
  const refreshEditor = async (session, native) => {
    const editor = editingNote;
    if (session !== noteEditorSession || !editor) return;
    if (isNoteDirty() && !native) {
      showNoteConflict('This note changed elsewhere. Your draft is still open; save will check the original revision.');
      return;
    }
    let snapshot;
    try {
      // Native events carry UUIDs; reading by UUID also yields a definitive
      // not_found if sync purged the undo tombstone before this window read it.
      snapshot = await readContentSnapshot('note', native ? { uuid: editor.uuid } : editor);
    } catch (err) {
      if (noteEditorSession !== session || editingNote !== editor) return;
      if (['deleted', 'not_found'].includes(err?.code)) {
        const listed = await loadNotes();
        if (noteEditorSession !== session || editingNote !== editor) return;
        if (listed && !notes.some(note => note.uuid === editor.uuid)) {
          if (isNoteDirty()) showNoteConflict('This note was deleted. Your unsaved draft is still open; copy its contents before closing.');
          else await closeNoteEditorWithGuard();
          await loadPinnedNotes();
          return;
        }
      }
      showNoteConflict('Failed to refresh this note: ' + errorMessage(err));
      return;
    }
    if (noteEditorSession !== session || editingNote !== editor) return;
    if (native && snapshot.record.revision === editingNoteBaseline?.revision &&
        snapshot.profile_id === editingNoteBaseline.profileId) {
      await loadNotes();
      await loadPinnedNotes();
      return;
    }
    if (isNoteDirty()) {
      showNoteConflict('This note changed elsewhere. Your draft is still open; save will check the original revision.');
      return;
    }
    editingNote = { ...snapshot.model };
    editingNoteBaseline = baselineFromSnapshot(snapshot);
    noteConflictMessage = '';
    notes = notes.map(note => Number(note.id) === Number(snapshot.model.id) ? snapshot.model : note);
    const active = document.activeElement;
    const selector = active?.matches('.note-title-input') ? '.note-title-input'
      : active?.matches('.note-content-input') ? '.note-content-input' : null;
    const selection = selector && root.contains(active)
      ? [active.selectionStart, active.selectionEnd, active.selectionDirection] : null;
    renderEditor();
    const field = selection && root.querySelector(selector);
    if (field) {
      field.focus({ preventScroll: true });
      field.setSelectionRange(...selection);
    }
    await loadPinnedNotes();
  };
  window.addEventListener('snippets:sync-complete', refresh);
  window.addEventListener('agent:content-changed', refresh);
  window.addEventListener('resolution:notes', async (event) => {
    if (!root) return;
    // A restored copy may have needed a new folder. Refresh the tree only;
    // never navigate away from a draft to display the recovered record.
    try { folders = await call('list_note_folders'); renderFolders(); }
    catch (err) { showToast('Could not refresh folders: '+errorMessage(err),'error'); }
    await refresh(event);
  });
}

async function collectAllNotesForAi() {
  if (!folders.length) await loadFolders();
  const result = [];
  for (const folder of folders) {
    const rows = await call('list_notes', { folderId: folder.id }).catch(() => []);
    result.push(...rows);
  }
  return result;
}

async function findNoteForAi(detail) {
  const allNotes = await collectAllNotesForAi();
  if (detail.noteUuid) {
    return allNotes.find(n => n.uuid === detail.noteUuid) || null;
  }
  const query = String(detail.query || '').trim().toLowerCase();
  if (!query) return null;
  return allNotes.find(n => (
    String(n.title || '').toLowerCase().includes(query)
    || String(n.content || '').toLowerCase().includes(query)
  )) || null;
}

async function findNoteForViewHistory(detail) {
  const allNotes = await collectAllNotesForAi();
  if (detail.objectUuid) {
    return allNotes.find(note => note.uuid === detail.objectUuid) || null;
  }
  if (detail.objectId != null) {
    return allNotes.find(note => Number(note.id) === Number(detail.objectId)) || null;
  }
  if (detail.title) {
    return allNotes.find(note => String(note.title || '') === String(detail.title)) || null;
  }
  return null;
}

async function openNoteFromAi(detail) {
  const target = await findNoteForAi(detail);
  if (!target) {
    showToast('AI note target not found', 'error');
    return;
  }
  await openEditor(target);
}

async function openNoteFromViewHistory(detail) {
  const target = await findNoteForViewHistory(detail);
  if (!target) {
    showToast('Note from history was deleted', 'error');
    return;
  }
  await openEditor(target);
}

function renderRightEmpty() {
  const right = root.querySelector('#notes-right');
  if (!right) return;
  right.innerHTML = '<p style="padding:16px;color:var(--text-muted)">Select a folder</p>';
}

function renderNotesList() {
  const right = root.querySelector('#notes-right');
  if (!right) return;
  right.innerHTML = '';

  const folder = folders.find(f => f.id === selectedFolderId);
  const header = el('div', { class: 'notes-panel-header' });
  header.appendChild(el('span', { text: folder ? folder.name : 'Notes', class: 'notes-panel-title' }));
  const newBtn = el('button', { text: '+ New Note' });
  newBtn.addEventListener('click', onNewNote);
  header.appendChild(newBtn);
  right.appendChild(header);

  if (!notes.length) {
    right.appendChild(el('p', { text: 'No notes yet', style: 'padding:12px;color:var(--text-muted)' }));
    return;
  }

  const baseItemHeight = 36;
  const list = el('div', { class: 'notes-list' });

  notes.forEach((n, index) => {
    const isExpanded = expandedNoteIdx === index;
    const hasMarkdown = hasMarkdownMarkers(n.content);

    const card = el('div', { class: 'note-card' });

    // Title row (click -> open editor)
    const titleRow = el('div', { class: 'note-card-title' });
    if (n.is_pinned) {
      titleRow.appendChild(el('span', { class: 'pin-dot' }));
    }
    const titleText = el('span', { class: 'note-card-title-text' });
    titleText.textContent = n.title || '(untitled)';
    titleRow.appendChild(titleText);
    card.appendChild(titleRow);

    // Preview subtitle (first line, truncated)
    const firstLine = (n.content || '').split('\n').find(l => l.trim()) || '';
    const previewText = firstLine.replace(/^#+\s*/, '').substring(0, 120);
    card.appendChild(el('div', { text: previewText || '(empty)', class: 'note-card-preview' }));

    // Expandable content area
    if (isExpanded) {
      const expandContent = el('div', { class: 'expand-content' });
      expandContent.style.height = (baseItemHeight * expandMultiplier) + 'px';

      if (hasMarkdown) {
        const mdDiv = el('div', { class: 'markdown-body' });
        mdDiv.style.fontSize = '13px';
        mdDiv.innerHTML = marked(n.content);
        enhanceMarkdownFigures(mdDiv);
        expandContent.appendChild(mdDiv);
      } else {
        const pre = document.createElement('pre');
        pre.style.cssText = "font-family:'SF Mono','Fira Code',monospace;font-size:13px;color:var(--text);white-space:pre-wrap;word-break:break-word;margin:0;padding:6px 0";
        pre.textContent = n.content;
        expandContent.appendChild(pre);
      }
      card.appendChild(expandContent);
      card.style.background = 'var(--bg-secondary)';
      card.style.borderLeftColor = 'var(--accent)';
    }

    // Expand handle (thin bar at bottom, matches snippets exactly)
    const handle = el('div', { class: 'expand-handle' + (isExpanded ? ' open' : '') });
    handle.textContent = isExpanded ? '\u25B2' : '\u25BC';
    handle.addEventListener('click', (e) => {
      e.stopPropagation();
      expandedNoteIdx = isExpanded ? null : index;
      renderNotesList();
    });
    card.appendChild(handle);

    // Click title area -> open editor
    titleRow.style.cursor = 'pointer';
    titleRow.addEventListener('click', (e) => {
      e.stopPropagation();
      openEditor(n);
    });

    // Click preview -> also open editor
    card.querySelector('.note-card-preview').addEventListener('click', (e) => {
      e.stopPropagation();
      openEditor(n);
    });

    list.appendChild(card);
  });

  right.appendChild(list);
}

// ── Note editor ─────────────────────────────────────────────

async function onNewNote() {
  if (!(await leaveCurrentNoteEditor())) return;
  const requestSession = ++noteEditorSession;
  const savedDraft = readNewNoteDraft();
  let restore = false;
  if (savedDraft) {
    const body = el('p', { text: 'Found an unsaved local note draft. Restoring it creates a new copy in the current profile.' });
    try {
      await showModal({
        title: 'Unsaved note draft',
        body,
        cancelText: 'Start empty',
        confirmText: 'Restore new copy',
        onConfirm: () => { restore = true; },
        extraActions: [{ text: 'Discard draft', className: 'btn-danger', onClick: () => { clearNewNoteDraft(); return true; } }],
      });
    } catch {}
  }
  if (noteEditorSession !== requestSession || editingNote) return;
  editingNote = {
    id: null,
    title: restore ? String(savedDraft.snapshot.title || '') : '',
    content: restore ? String(savedDraft.snapshot.content || '') : '',
    is_pinned: false,
    folder_id: selectedFolderId,
  };
  editingNoteBaseline = null;
  editingNoteSourceDraftKey = null;
  noteConflictMessage = '';
  previewMode = false;
  renderEditor();
}

function hasMarkdownMarkers(text) {
  if (!text) return false;
  return /^#{1,6}\s|^\*\*|^- |\*\*|```|^\|.*\||!\[[^\]]*]\(/m.test(text);
}

async function openEditor(note) {
  const request = ++noteNavigationRequest;
  const previousEditor = editingNote;
  const previousSession = noteEditorSession;
  const previousSnapshot = previousEditor ? noteEditorSnapshot() : null;
  if (previousEditor && isNoteDirty()) {
    if (!(await confirmDiscardNoteChanges())) return false;
    if (!noteNavigationStillCurrent(request, previousEditor, previousSession, previousSnapshot)) return false;
  }
  let snapshot;
  try {
    snapshot = await readContentSnapshot('note', note);
  } catch (err) {
    showToast('Failed to open note: ' + errorMessage(err), 'error');
    return false;
  }
  if (!noteNavigationStillCurrent(request, previousEditor, previousSession, previousSnapshot)) {
    if (editingNote === previousEditor && noteEditorSession === previousSession) {
      showNoteConflict('Navigation cancelled because this note changed while the destination was loading.');
    }
    return false;
  }
  const currentBaseline = baselineFromSnapshot(snapshot);
  const draftEntry = findNoteDraft(currentBaseline);
  const savedDraft = draftEntry?.draft || null;
  const matchingDraft = savedDraft && draftMatchesIdentity(savedDraft, currentBaseline);
  let restoredBaseline = null;
  if (matchingDraft && !isNoteRecoveryDraftKey(draftEntry.key)) {
    try { restoredBaseline = baselineFromDraft(savedDraft, 'note'); } catch {}
  }
  let recoveryChoice = null;
  if (savedDraft && !restoredBaseline) {
    recoveryChoice = await chooseUnsafeNoteDraft(savedDraft, noteEditorSnapshotFromModel(snapshot.model));
    if (!noteNavigationStillCurrent(request, previousEditor, previousSession, previousSnapshot)) return false;
    if (recoveryChoice === 'current' && !archiveUnsafeNoteDraft(draftEntry.key, currentBaseline)) {
      showToast('Could not protect the local draft. The current note was not opened.', 'error');
      return false;
    }
  }

  if (previousEditor) discardCurrentNoteEditorState();
  noteEditorSession += 1;
  if (snapshot.model.folder_id != null && selectedFolderId !== snapshot.model.folder_id) {
    selectedFolderId = snapshot.model.folder_id;
    renderFolders();
  }
  editingNoteBaseline = currentBaseline;
  editingNoteSourceDraftKey = null;
  if (savedDraft && !restoredBaseline) {
    const sourceDraftKey = draftEntry.key;
    if (recoveryChoice === 'discard') clearNoteDraftByKey(sourceDraftKey);
    if (recoveryChoice === 'recover') {
      editingNote = {
        id: null,
        uuid: null,
        folder_id: snapshot.model.folder_id,
        title: String(savedDraft.snapshot.title || ''),
        content: String(savedDraft.snapshot.content || ''),
        is_pinned: !!savedDraft.snapshot.is_pinned,
      };
      editingNoteBaseline = null;
      editingNoteSourceDraftKey = sourceDraftKey;
      noteConflictMessage = 'Recovered as a new copy. The current saved note will not be changed.';
      previewMode = !!editingNote.content.trim();
      renderEditor();
      return true;
    }
    editingNote = { ...snapshot.model };
  } else if (restoredBaseline) {
    editingNoteBaseline = restoredBaseline;
    editingNoteSourceDraftKey = draftEntry.key;
    editingNote = { ...restoredBaseline.snapshot.model, ...savedDraft.snapshot };
  } else {
    editingNote = { ...snapshot.model };
  }
  noteConflictMessage = '';
  if (savedDraft && !draftMatchesIdentity(savedDraft, currentBaseline)) {
    noteConflictMessage = 'Saved draft needs manual rebase and was not restored.';
  } else if (savedDraft && !draftMatchesBaseline(savedDraft, currentBaseline)) {
    noteConflictMessage = 'This draft is based on an older revision. Save will check it before replacing newer content.';
  }
  // Always open existing notes in preview — double-click switches to edit.
  // Empty notes fall back to edit so the user can type straight away.
  previewMode = !!(editingNote.content && editingNote.content.trim());
  renderEditor();
  recordCurrentNoteView(editingNote);
  return true;
}

function noteNavigationStillCurrent(request, editor, session, snapshot) {
  if (noteNavigationRequest !== request || noteEditorSession !== session || editingNote !== editor) return false;
  return !editor || sameNoteEditorSnapshot(noteEditorSnapshot(), snapshot);
}

function noteEditorSnapshotFromModel(note) {
  return {
    title: String(note?.title || ''),
    content: String(note?.content || ''),
    is_pinned: !!note?.is_pinned,
  };
}

function noteEditorSnapshot() {
  return {
    title: String(editingNote?.title || ''),
    content: String(editingNote?.content || ''),
    is_pinned: !!editingNote?.is_pinned,
  };
}

function sameNoteEditorSnapshot(a, b) {
  return !!a && !!b && a.title === b.title && a.content === b.content && a.is_pinned === b.is_pinned;
}

function isNoteDirty() {
  if (!editingNote) return false;
  const model = editingNoteBaseline?.snapshot?.model;
  if (!model) {
    const current = noteEditorSnapshot();
    return !!(current.title || current.content || current.is_pinned);
  }
  return !sameNoteEditorSnapshot(noteEditorSnapshot(), {
    title: String(model.title || ''),
    content: String(model.content || ''),
    is_pinned: !!model.is_pinned,
  });
}

function noteDraftKey(baseline = editingNoteBaseline) {
  return baseline?.uuid ? NOTE_EDIT_DRAFT_PREFIX + baseline.uuid : NOTE_NEW_DRAFT_KEY;
}

function noteRecoveryDraftPrefix(baseline) {
  return baseline?.uuid ? NOTE_RECOVERY_DRAFT_PREFIX + baseline.uuid + '_' : '';
}

function isNoteRecoveryDraftKey(key) {
  return !!key && key.startsWith(NOTE_RECOVERY_DRAFT_PREFIX);
}

function readNewNoteDraft() {
  try {
    const parsed = JSON.parse(localStorage.getItem(NOTE_NEW_DRAFT_KEY) || 'null');
    return parsed?.snapshot ? parsed : null;
  } catch {
    return null;
  }
}

function clearNewNoteDraft() {
  try { localStorage.removeItem(NOTE_NEW_DRAFT_KEY); } catch {}
}

function readNoteDraftByKey(key) {
  if (!key) return null;
  try {
    const parsed = JSON.parse(localStorage.getItem(key) || 'null');
    if (!parsed?.snapshot) return null;
    return parsed;
  } catch {
    return null;
  }
}

function findNoteDraft(baseline) {
  const workingKey = noteDraftKey(baseline);
  const workingDraft = readNoteDraftByKey(workingKey);
  if (workingDraft) return { key: workingKey, draft: workingDraft };
  const recoveryPrefix = noteRecoveryDraftPrefix(baseline);
  if (!recoveryPrefix) return null;
  try {
    const keys = Object.keys(localStorage)
      .filter(key => key.startsWith(recoveryPrefix))
      .sort()
      .reverse();
    for (const key of keys) {
      const draft = readNoteDraftByKey(key);
      if (draft) return { key, draft };
    }
  } catch {}
  return null;
}

function archiveUnsafeNoteDraft(sourceKey, baseline) {
  if (!sourceKey) return null;
  if (isNoteRecoveryDraftKey(sourceKey)) return sourceKey;
  const prefix = noteRecoveryDraftPrefix(baseline);
  if (!prefix) return null;
  try {
    const raw = localStorage.getItem(sourceKey);
    if (raw === null) return null;
    const suffix = globalThis.crypto?.randomUUID?.() || `${Date.now()}_${Math.random().toString(36).slice(2)}`;
    const recoveryKey = prefix + suffix;
    localStorage.setItem(recoveryKey, raw);
    if (localStorage.getItem(recoveryKey) !== raw) return null;
    localStorage.removeItem(sourceKey);
    return recoveryKey;
  } catch {
    return null;
  }
}

function persistNoteDraft() {
  const key = noteDraftKey();
  if (!key) return;
  try {
    if (!isNoteDirty()) {
      localStorage.removeItem(key);
      return;
    }
    localStorage.setItem(key, JSON.stringify({
      updatedAt: new Date().toISOString(),
      ...draftEnvelope(noteEditorSnapshot(), editingNoteBaseline),
    }));
  } catch {}
}

function clearNoteDraft(baseline = editingNoteBaseline) {
  const key = noteDraftKey(baseline);
  if (!key) return;
  try { localStorage.removeItem(key); } catch {}
}

function clearNoteDraftByKey(key) {
  if (!key) return;
  try { localStorage.removeItem(key); } catch {}
}

async function chooseUnsafeNoteDraft(draft, currentSnapshot) {
  const body = el('div');
  body.style.cssText = 'display:flex;flex-direction:column;gap:8px;font-size:13px;line-height:1.45;color:var(--text)';
  body.appendChild(el('p', {
    text: 'This draft belongs to a different or unverifiable profile/record. It cannot be attached to the current note.',
    style: 'margin:0',
  }));
  for (const [label, snapshot] of [['Current saved note', currentSnapshot], ['Local draft', draft.snapshot]]) {
    body.appendChild(el('strong', { text: label }));
    const comparison = el('pre');
    comparison.style.cssText = 'margin:0;max-height:120px;overflow:auto;white-space:pre-wrap;word-break:break-word;background:var(--bg-secondary);padding:8px;border-radius:5px';
    comparison.textContent = [snapshot.title || '(untitled)', snapshot.content || ''].filter(Boolean).join('\n');
    body.appendChild(comparison);
  }
  try {
    return await showModal({
      title: 'Draft recovery required',
      body,
      cancelText: 'Open current',
      confirmText: 'Recover as new copy',
      onConfirm: () => 'recover',
      extraActions: [{
        text: 'Discard draft',
        className: 'btn-danger',
        onClick: () => 'discard',
      }],
    });
  } catch {
    return 'current';
  }
}

async function confirmDiscardNoteChanges() {
  const body = el('div');
  body.style.cssText = 'display:flex;flex-direction:column;gap:8px;font-size:13px;line-height:1.45;color:var(--text)';
  body.appendChild(el('p', {
    text: 'This note has unsaved changes. Discard them and leave the editor?',
    style: 'margin:0',
  }));
  body.appendChild(el('p', {
    text: 'Choose Continue editing to keep the editor and its local draft open.',
    style: 'margin:0;color:var(--text-muted)',
  }));
  try {
    await showModal({
      title: 'Discard unsaved note changes?',
      body,
      cancelText: 'Continue editing',
      confirmText: 'Discard',
      onConfirm: () => true,
    });
    return true;
  } catch {
    return false;
  }
}

async function closeNoteEditorWithGuard() {
  if (!(await leaveCurrentNoteEditor())) return false;
  renderNotesList();
  return true;
}

async function leaveCurrentNoteEditor() {
  if (!editingNote) return true;
  const editor = editingNote;
  const session = noteEditorSession;
  if (isNoteDirty() && !(await confirmDiscardNoteChanges())) return false;
  if (noteEditorSession !== session || editingNote !== editor) return false;
  discardCurrentNoteEditorState();
  noteEditorSession += 1;
  noteNavigationRequest += 1;
  return true;
}

function discardCurrentNoteEditorState() {
  clearNoteDraft();
  clearNoteDraftByKey(editingNoteSourceDraftKey);
  editingNote = null;
  editingNoteBaseline = null;
  editingNoteSourceDraftKey = null;
  noteConflictMessage = '';
  previewMode = false;
}

function recordCurrentNoteView(note) {
  if (!note || !note.id || window.__keyboardHelperActiveTab !== 'notes') return;
  window.dispatchEvent(new CustomEvent('view-history:record', {
    detail: {
      key: `note:${note.uuid || note.id}`,
      moduleId: 'notes',
      objectType: 'note',
      objectId: note.id,
      objectUuid: note.uuid || null,
      title: note.title || '(untitled)',
      label: 'Notes',
      icon: '🗒️',
      detail: {},
    },
  }));
}

function renderEditor() {
  const right = root.querySelector('#notes-right');
  if (!right) return;
  right.innerHTML = '';

  // Back button
  const backBtn = el('button', { text: '\u2190 Back', class: 'btn-secondary', style: 'margin-bottom:12px' });
  backBtn.addEventListener('click', closeNoteEditorWithGuard);
  right.appendChild(backBtn);

  // Title
  const titleInput = document.createElement('input');
  titleInput.className = 'note-title-input';
  titleInput.placeholder = 'Note title';
  titleInput.value = editingNote.title;
  titleInput.addEventListener('input', () => {
    editingNote.title = titleInput.value;
    persistNoteDraft();
  });
  right.appendChild(titleInput);

  const conflict = el('div', { class: 'note-editor-conflict', text: noteConflictMessage });
  conflict.style.display = noteConflictMessage ? '' : 'none';
  right.appendChild(conflict);

  // Toolbar
  const toolbar = el('div', { class: 'note-toolbar' });
  const pinBtn = el('button', {
    text: '\uD83D\uDCCC',
    class: editingNote.is_pinned ? 'note-icon-action active' : 'note-icon-action',
    title: editingNote.is_pinned ? 'Unpin note' : 'Pin note',
  });
  pinBtn.addEventListener('click', () => {
    editingNote.is_pinned = !editingNote.is_pinned;
    renderEditor();
  });
  toolbar.appendChild(pinBtn);

  const shareBtn = el('button', {
    text: '\uD83D\uDD17',
    class: 'note-icon-action',
    title: editingNote.uuid ? 'Share public link' : 'Create note and share public link',
  });
  shareBtn.addEventListener('click', () => openShareLinkModal({
    itemType: 'note',
    itemUuid: editingNote.uuid,
    title: editingNote.title || 'Shared note',
    onBeforeCreate: saveEditingNoteForShare,
  }));
  toolbar.appendChild(shareBtn);

  const copyBtn = el('button', {
    text: 'Copy',
    class: 'btn-secondary',
    style: 'font-size:12px;padding:4px 10px',
  });
  copyBtn.addEventListener('click', async () => {
    const ta = right.querySelector('.note-content-input');
    if (ta) editingNote.content = ta.value;
    await navigator.clipboard.writeText(editingNote.content || '');
    showToast('Copied to clipboard', 'success');
  });
  toolbar.appendChild(copyBtn);

  const previewBtn = el('button', {
    text: previewMode ? 'Edit' : 'Preview',
    class: 'btn-secondary',
    style: 'font-size:12px;padding:4px 10px',
  });
  previewBtn.addEventListener('click', () => {
    if (!previewMode) {
      // save current textarea content before switching
      const ta = right.querySelector('.note-content-input');
      if (ta) editingNote.content = ta.value;
    }
    previewMode = !previewMode;
    renderEditor();
  });
  toolbar.appendChild(previewBtn);
  right.appendChild(toolbar);

  // Content area
  if (previewMode) {
    const previewDiv = el('div', { class: 'note-preview markdown-body' });
    previewDiv.innerHTML = editingNote.content ? marked(editingNote.content) : '<p style="color:var(--text-muted)">(empty)</p>';
    enhanceMarkdownFigures(previewDiv);
    previewDiv.title = 'Double-click to edit';
    previewDiv.addEventListener('dblclick', () => {
      previewMode = false;
      renderEditor();
    });
    right.appendChild(previewDiv);
  } else {
    const textarea = document.createElement('textarea');
    textarea.className = 'note-content-input';
    textarea.placeholder = 'Write your note here... (Markdown supported)';
    textarea.value = editingNote.content;
    textarea.addEventListener('input', () => {
      editingNote.content = textarea.value;
      persistNoteDraft();
    });
    right.appendChild(textarea);
    attachToolbar(textarea, { enableImageUpload: true });
  }

  // Action buttons
  const actions = el('div', { class: 'note-actions' });
  const saveBtn = el('button', { text: 'Save' });
  saveBtn.addEventListener('click', onSaveNote);
  actions.appendChild(saveBtn);

  const cancelBtn = el('button', { text: 'Cancel', class: 'btn-secondary' });
  cancelBtn.addEventListener('click', closeNoteEditorWithGuard);
  actions.appendChild(cancelBtn);

  if (editingNote.id) {
    const delBtn = el('button', { text: 'Delete', class: 'btn-danger' });
    delBtn.addEventListener('click', onDeleteNote);
    actions.appendChild(delBtn);
  }
  right.appendChild(actions);
}

function showNoteConflict(message) {
  noteConflictMessage = String(message || '');
  const conflict = root?.querySelector('.note-editor-conflict');
  if (!conflict) return;
  conflict.textContent = noteConflictMessage;
  conflict.style.display = noteConflictMessage ? '' : 'none';
}

async function onSaveNote() {
  const promise = noteSavePromise || startNoteSave({ closeIfUnchanged: true, syncShare: true });
  try {
    return await promise;
  } catch (err) {
    showToast('Failed to save note: ' + errorMessage(err), 'error');
    return null;
  }
}

function startNoteSave(options) {
  const promise = saveCurrentNote(options);
  noteSavePromise = promise;
  const clear = () => {
    if (noteSavePromise === promise) noteSavePromise = null;
  };
  promise.then(clear, clear);
  return promise;
}

async function saveCurrentNote({ closeIfUnchanged, syncShare }) {
  if (!editingNote) throw new Error('No note is being edited');
  const editorAtRequest = editingNote;
  const sessionAtRequest = noteEditorSession;
  const originalBaseline = editingNoteBaseline;
  const sourceDraftKey = editingNoteSourceDraftKey;
  const sent = noteEditorSnapshot();
  const noteId = editorAtRequest.id;
  const folderId = editorAtRequest.folder_id ?? selectedFolderId;
  const wasExisting = Boolean(noteId);
  let result;
  if (wasExisting) {
    result = await call('update_note', {
      id: noteId,
      title: sent.title,
      content: sent.content,
      isPinned: sent.is_pinned,
      expectedRevision: expectedRevision(originalBaseline),
    });
  } else {
    result = await call('create_note', {
      folderId,
      title: sent.title,
      content: sent.content,
    });
  }
  const snapshot = committedSnapshot(result, 'note', wasExisting ? noteId : null);
  const committed = snapshot.model;
  const stillCurrent = noteEditorSession === sessionAtRequest && editorAtRequest === editingNote;
  const laterDraft = stillCurrent ? noteEditorSnapshot() : null;
  const changedDuringSave = !sameNoteEditorSnapshot(laterDraft, sent);
  if (!stillCurrent) {
    if (selectedFolderId === committed.folder_id) {
      notes = notes.map(note => Number(note.id) === Number(committed.id) ? committed : note);
      if (!notes.some(note => Number(note.id) === Number(committed.id))) notes = [committed, ...notes];
    }
    await loadPinnedNotes();
    showToast(wasExisting ? 'Note updated' : 'Note created', 'success');
    if (syncShare && wasExisting) syncSharedNoteAfterSave(committed.uuid);
    return { itemUuid: committed.uuid, title: committed.title || 'Shared note' };
  }
  editingNoteBaseline = baselineFromSnapshot(snapshot);
  editingNoteSourceDraftKey = null;
  editingNote = changedDuringSave
    ? { ...committed, ...laterDraft }
    : { ...committed, ...(!wasExisting ? { is_pinned: sent.is_pinned } : {}) };
  noteConflictMessage = '';
  notes = notes.map(note => Number(note.id) === Number(committed.id) ? committed : note);
  if (!notes.some(note => Number(note.id) === Number(committed.id))) notes = [committed, ...notes];
  if (closeIfUnchanged && !changedDuringSave) {
    clearNoteDraft(wasExisting ? editingNoteBaseline : originalBaseline);
    if (sourceDraftKey) clearNoteDraftByKey(sourceDraftKey);
    editingNote = null;
    editingNoteBaseline = null;
    editingNoteSourceDraftKey = null;
    previewMode = false;
    noteEditorSession += 1;
    await loadNotes();
  } else {
    if (!wasExisting) clearNewNoteDraft();
    if (sourceDraftKey && sourceDraftKey !== noteDraftKey(editingNoteBaseline)) {
      clearNoteDraftByKey(sourceDraftKey);
    }
    persistNoteDraft();
    renderEditor();
  }
  await loadPinnedNotes();
  showToast(wasExisting ? 'Note updated' : 'Note created', 'success');
  if (syncShare && wasExisting) syncSharedNoteAfterSave(committed.uuid);
  return { itemUuid: committed.uuid, title: committed.title || 'Shared note' };
}

async function syncSharedNoteAfterSave(itemUuid) {
  let link;
  try {
    link = await call('get_share_link', { itemType: 'note', itemUuid });
  } catch {
    return;
  }
  if (!link) return;

  try {
    await doSync({itemType:'note',itemUuid});
    showToast('Public link synced', 'success');
  } catch (err) {
    if (String(err).includes('Sync paused for this record')) {
      showToast('Note saved locally. Sync is paused for this note; its public link is unchanged.');
      return;
    }
    showToast('Note saved locally. The public link will update after the next successful sync.');
  }
}

async function saveEditingNoteForShare() {
  if (!editingNote) return null;
  const right = root.querySelector('#notes-right');
  const titleInput = right?.querySelector('.note-title-input');
  const textarea = right?.querySelector('.note-content-input');
  if (titleInput) editingNote.title = titleInput.value;
  if (textarea) editingNote.content = textarea.value;

  if (noteSavePromise) return noteSavePromise;
  return startNoteSave({ closeIfUnchanged: false, syncShare: false });
}

async function onDeleteNote() {
  if (!editingNote?.id || !editingNoteBaseline) return;
  const editorAtRequest = editingNote;
  const sessionAtRequest = noteEditorSession;
  const noteId = editorAtRequest.id;
  const baselineAtRequest = editingNoteBaseline;
  try {
    const body = el('p', { text: `Delete "${editorAtRequest.title || '(untitled)'}"?` });
    await showModal({
      title: 'Delete Note',
      body,
      onConfirm: async () => {
        await call('delete_note', { id: noteId, expectedRevision: expectedRevision(baselineAtRequest) });
        showToast('Note deleted', 'success');
      },
    });
    notes = notes.filter(note => Number(note.id) !== Number(noteId));
    if (noteEditorSession === sessionAtRequest && editingNote === editorAtRequest) {
      editingNote = null;
      editingNoteBaseline = null;
      editingNoteSourceDraftKey = null;
      noteConflictMessage = '';
      previewMode = false;
      noteEditorSession += 1;
      await loadNotes();
    }
    await loadPinnedNotes();
  } catch (_) { /* cancelled */ }
}

// ── DOM helper ──────────────────────────────────────────────

function el(tag, opts = {}) {
  const e = document.createElement(tag);
  if (opts.class) e.className = opts.class;
  if (opts.text) e.textContent = opts.text;
  if (opts.id) e.id = opts.id;
  if (opts.style) e.setAttribute('style', opts.style);
  if (opts.title) e.title = opts.title;
  return e;
}

// ── Scoped CSS ──────────────────────────────────────────────

function notesCSS() {
  return `
.notes-wrap {
  --notes-folder-width: 260px;
  display: flex;
  flex-direction: column;
  height: 100%;
  gap: 0;
}

.notes-body {
  display: flex;
  flex: 1;
  min-height: 0;
  gap: 0;
  overflow: hidden;
}

.notes-body.folder-resizing,
.notes-body.folder-resizing * {
  cursor: col-resize !important;
  user-select: none !important;
}

.pinned-chips-row {
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 6px 12px;
  border-bottom: 1px solid var(--border);
  flex-shrink: 0;
  flex-wrap: wrap;
  min-height: 36px;
}
.pinned-chips-row.empty { display: none; }

.pinned-chip {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 4px 12px 4px 8px;
  border: 1px solid var(--border);
  border-radius: 4px;
  font-size: 12px;
  font-weight: 600;
  cursor: pointer;
  transition: all 0.15s;
  background: transparent;
  color: var(--text);
  user-select: none;
  max-width: 240px;
}
.pinned-chip:hover {
  border-color: var(--text-muted);
  background: var(--bg-secondary);
}
.pinned-chip-icon {
  font-size: 11px;
  line-height: 1;
}
.pinned-chip-label {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.notes-chip-dnd-placeholder {
  display: inline-flex;
  border: 2px dashed var(--accent);
  border-radius: 4px;
  opacity: 0.55;
  pointer-events: none;
  flex-shrink: 0;
  background: rgba(56, 139, 253, 0.05);
}

.notes-left {
  width: var(--notes-folder-width, 260px);
  min-width: var(--notes-folder-width, 260px);
  max-width: var(--notes-folder-width, 260px);
  flex: 0 0 var(--notes-folder-width, 260px);
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

.notes-folder-resizer {
  flex: 0 0 7px;
  width: 7px;
  position: relative;
  cursor: col-resize;
  touch-action: none;
  background: transparent;
}

.notes-folder-resizer::before {
  content: '';
  position: absolute;
  top: 0;
  bottom: 0;
  left: 3px;
  width: 1px;
  background: var(--border);
  transition: background 0.15s, left 0.15s, width 0.15s, opacity 0.15s;
}

.notes-folder-resizer:hover::before,
.notes-folder-resizer.dragging::before {
  left: 2px;
  width: 3px;
  background: var(--accent);
  opacity: 0.9;
}

.notes-folder-resizer.dragging {
  background: rgba(56, 139, 253, 0.06);
}

.notes-right {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
  padding: 0 16px 16px 16px;
  overflow: auto;
}

.notes-panel-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 12px 12px 8px 12px;
  border-bottom: 1px solid var(--border);
  margin-bottom: 8px;
}

.notes-panel-title {
  font-weight: 600;
  font-size: 15px;
}

.notes-folder-list {
  flex: 1;
  overflow-y: auto;
  padding: 6px;
}

.notes-folder-item {
  display: flex;
  align-items: center;
  min-height: 30px;
  padding: 0 6px 0 var(--folder-indent, 6px);
  border-radius: 4px;
  cursor: pointer;
  transition: background 0.15s, border-color 0.15s, opacity 0.15s;
  margin-bottom: 2px;
  position: relative;
  gap: 4px;
  border: 1px solid transparent;
  user-select: none;
}

.notes-folder-item:hover {
  background: var(--bg-secondary);
  border-color: var(--border);
}

.notes-folder-item.active {
  background: var(--bg-tertiary);
  border-color: rgba(56, 139, 253, 0.55);
  box-shadow: inset 2px 0 0 var(--accent);
}

.notes-folder-item.folder-drag-source {
  opacity: 0.38;
}

.notes-folder-item.folder-drop-inside {
  background: rgba(56, 139, 253, 0.14);
  border-color: var(--accent);
}

.folder-grip {
  width: 16px;
  height: 22px;
  padding: 0;
  border: none;
  background: transparent;
  color: var(--text-muted);
  cursor: grab;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  border-radius: 4px;
  flex-shrink: 0;
  opacity: 0.62;
}

.folder-grip:hover {
  background: var(--bg-tertiary);
  color: var(--text);
  opacity: 1;
}

.folder-grip:active {
  cursor: grabbing;
}

.folder-arrow {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 16px;
  height: 16px;
  padding: 0;
  border: none;
  background: transparent;
  font-size: 10px;
  color: var(--text-muted);
  cursor: pointer;
  transition: transform 0.15s;
  flex-shrink: 0;
  user-select: none;
}

.folder-arrow.invisible {
  visibility: hidden;
}

.folder-arrow:hover {
  color: var(--text);
}

.folder-icon {
  width: 18px;
  font-size: 13px;
  flex-shrink: 0;
  text-align: center;
  margin-right: 0;
}

.folder-name {
  flex: 1;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 13px;
  min-width: 0;
}

.tree-connector {
  position: absolute;
  top: 0;
  bottom: 0;
  width: 1px;
  border-left: 1px dashed var(--border);
  background: transparent;
  opacity: 0.7;
}

.notes-folder-drop-line {
  height: 0;
  border-top: 2px solid var(--accent);
  margin: 2px 6px 4px var(--folder-drop-indent, 28px);
  border-radius: 999px;
  box-shadow: 0 0 0 1px rgba(56, 139, 253, 0.18);
  pointer-events: none;
}

.notes-folder-drag-ghost {
  background: var(--bg-secondary);
  border: 1px solid var(--accent);
  border-radius: 4px;
  opacity: 0.94;
  transform: rotate(-0.6deg);
  box-shadow: 0 16px 32px rgba(0,0,0,0.5);
}

.btn-small {
  padding: 4px 10px;
  font-size: 16px;
  line-height: 1;
}

.notes-folder-context-menu {
  position: fixed;
  z-index: 10000;
  min-width: 150px;
  padding: 4px;
  border: 1px solid var(--border);
  border-radius: 6px;
  background: var(--bg-secondary);
  box-shadow: 0 12px 32px rgba(0, 0, 0, 0.36);
}

.notes-folder-context-menu button {
  width: 100%;
  border: 0;
  border-radius: 4px;
  background: transparent;
  color: var(--text);
  cursor: pointer;
  font: inherit;
  font-size: 12px;
  padding: 7px 9px;
  text-align: left;
}

.notes-folder-context-menu button:hover {
  background: var(--bg-tertiary);
}

.notes-folder-context-menu button.danger:hover {
  color: var(--danger);
}

.notes-list {
  flex: 1;
  overflow-y: auto;
  padding: 0;
}

.note-card {
  padding: 10px 12px;
  border-bottom: 1px solid var(--border);
  border-left: 2px solid transparent;
  cursor: pointer;
  transition: all 0.15s;
  position: relative;
  overflow: hidden;
}

.note-card:hover {
  background: var(--bg-secondary);
  border-left-color: var(--accent);
}

.note-card-title {
  font-weight: 600;
  font-size: 14px;
  margin-bottom: 2px;
  display: flex;
  align-items: center;
  gap: 6px;
}

.note-card-title-text {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.note-card-preview {
  font-size: 12px;
  color: var(--text-muted);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.pin-dot {
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: #f0883e;
  flex-shrink: 0;
}

.note-card .expand-handle {
  height: 14px;
  display: flex;
  align-items: center;
  justify-content: center;
  font-size: 8px;
  color: var(--text-muted);
  opacity: 0;
  transition: opacity 0.15s;
  cursor: pointer;
}

.note-card:hover .expand-handle {
  opacity: 0.6;
}

.note-card .expand-handle.open {
  opacity: 0.8;
}

.note-card .expand-content {
  border-top: 1px solid var(--border);
  overflow-y: auto;
  padding: 8px 0;
  animation: note-expand 0.2s ease-out;
}

@keyframes note-expand {
  from { height: 0; opacity: 0; }
  to { opacity: 1; }
}

.note-title-input {
  font-size: 18px;
  font-weight: 600;
  background: transparent;
  border: none;
  border-bottom: 1px solid var(--border);
  color: var(--text);
  padding: 8px 0;
  margin-bottom: 12px;
  width: 100%;
  outline: none;
}

.note-title-input:focus {
  border-bottom-color: var(--accent);
}

.note-editor-conflict {
  margin: 8px 0;
  padding: 7px 9px;
  border: 1px solid var(--warning, #b8860b);
  border-radius: 5px;
  color: var(--warning, #b8860b);
  font-size: 12px;
}

.note-content-input {
  flex: 1;
  resize: none;
  font-family: 'SF Mono', 'Fira Code', monospace;
  font-size: 14px;
  line-height: 1.6;
  width: 100%;
  min-height: 300px;
  padding: 12px;
  margin-bottom: 12px;
}

.note-preview {
  flex: 1;
  overflow-y: auto;
  padding: 12px 0;
  min-height: 300px;
}

.note-preview h2 { font-size: 18px; margin: 12px 0 8px 0; }
.note-preview h3 { font-size: 16px; margin: 10px 0 6px 0; }
.note-preview h4 { font-size: 14px; margin: 8px 0 4px 0; }
.note-preview code {
  background: var(--bg-tertiary);
  padding: 2px 6px;
  border-radius: 3px;
  font-family: 'SF Mono', 'Fira Code', monospace;
  font-size: 13px;
}
.note-preview hr {
  border: none;
  border-top: 1px solid var(--border);
  margin: 12px 0;
}
.note-preview strong { color: var(--text); }

.note-toolbar {
  display: flex;
  gap: 6px;
  margin-bottom: 10px;
}

.note-actions {
  display: flex;
  gap: 8px;
  margin-top: 12px;
  padding-top: 12px;
  border-top: 1px solid var(--border);
}
`;
}
