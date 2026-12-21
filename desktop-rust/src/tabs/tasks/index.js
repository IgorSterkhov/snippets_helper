import { call } from '../../tauri-api.js';
import { showToast } from '../../components/toast.js';
import { showModal } from '../../components/modal.js';
import { tasksCSS } from './tasks-css.js';
import { renderCard, resetCollapseState, invalidateCheckboxCache, invalidateAllCheckboxCache, focusAfterReload } from './card.js';
import { renderPinnedChips, renderFilterDropdown } from './dropdown.js';
import { helpButton } from '../sql/sql-help.js';
import { TASKS_HELP_HTML } from './help-content.js';
import { installTaskDnd, commitCardMetaChange, commitCardReorder, commitCheckboxReorder, commitPinnedChipReorder } from './dnd.js';
import {
  anyTaskDirty,
  applyStagedTaskAggregate,
  loadTaskAggregate,
  markAllDirtyTaskIssues,
  markTaskIssue,
  registerCreatedTask,
  stageTaskAggregate,
  taskEntry,
  taskIsDirty,
  taskModel,
} from './task-editing.js';

// ── Module-level state ──────────────────────────────────────

const state = {
  root: null,
  categories: [],    // [{id, name, color, sort_order, ...}]
  statuses: [],      // [{id, name, color, sort_order, ...}]
  tasks: [],         // visible list (after filter)
  pinned: [],        // all pinned tasks for chip strip
  filter: {
    category: 'all', // 'all' | 'none' | string-of-id
    status:   'all',
  },
  layoutMode: 'one-col', // 'one-col' | 'two-col' | 'focus'
  expandedTaskId: null,  // selected/expanded task id
  selectedTask: null,    // task snapshot for Focus view, including outside-filter tasks
  focusCardExpanded: false,
  focusSearch: '',
  collapsedLinks: {
    enabled: false,
    marker: '◈',
    color: '#3fb950',
  },
  // Count of tasks with category_id=NULL / status_id=NULL. Derived from
  // `tasks` (unfiltered). Used to show the "None" item in dropdowns only
  // when there is something to show.
  orphanCatCount: 0,
  orphanStatusCount: 0,
};

const TASK_SYNC_TABLES = new Set([
  'task_categories',
  'task_statuses',
  'tasks',
  'task_checkboxes',
  'task_links',
]);

let syncRefreshListenerInstalled = false;
let aiTaskListenerInstalled = false;
let nativeTaskListenerInstalled = false;

// ── Public init ─────────────────────────────────────────────

export async function init(container) {
  if (state.root?.isConnected && anyTaskDirty()) {
    markAllDirtyTaskIssues('Tasks were not reloaded because an unsaved task draft is still open.');
    return;
  }
  state.root = container;
  container.innerHTML = '';

  const style = document.createElement('style');
  style.textContent = tasksCSS();
  container.appendChild(style);

  container.appendChild(buildLayout());

  // Restore layout mode from settings (best-effort).
  try {
    const saved = await call('get_setting', { key: 'tasks_layout_mode' });
    if (saved === 'two-col' || saved === 'one-col' || saved === 'focus') {
      state.layoutMode = saved;
    }
  } catch { /* ignore */ }
  applyLayoutMode();

  // Apply saved checkbox font size as a CSS root var — takes effect
  // immediately without touching scoped styles.
  try {
    const cbFont = await call('get_setting', { key: 'tasks_checkbox_font_size' });
    if (cbFont) {
      const n = parseInt(cbFont, 10);
      if (Number.isFinite(n) && n >= 10 && n <= 20) {
        document.documentElement.style.setProperty('--task-cb-font-size', n + 'px');
      }
    }
  } catch { /* default via CSS fallback */ }

  await loadCollapsedLinkSettings();
  await Promise.all([loadCategories(), loadStatuses()]);
  await loadTasks();
  await loadPinned();
  await resetCollapseState();
  await renderAll();
  installSyncRefreshListener();
  installNativeTaskListener();
  installAiTaskListener();

  // Pointer-based DnD: card → dropdown item / card → card / checkbox → row.
  // New model (v1.3.23): the DOM is reordered live during drag; on drop
  // we pass the full ordered-ids list for the backend reorder_tasks call.
  installTaskDnd(container, {
    onTaskMetaChange: async (taskId, kind, newId) => {
      if (await commitCardMetaChange(state, taskId, kind, newId)) await reloadTasks();
    },
    onTaskReorderCommit: async (_draggedId, orderedIds) => {
      if (await commitCardReorder(state, _draggedId, orderedIds)) await reloadTasks();
    },
    onCheckboxReorderCommit: async (taskId, draggedId, orderedIds, nestUnder) => {
      if (!(await commitCheckboxReorder(taskId, draggedId, orderedIds, nestUnder))) return false;
      invalidateCheckboxCache(taskId);
      await renderTaskList();
      focusAfterReload(`[data-cb-id="${draggedId}"] .tcb-text[contenteditable="true"]`);
      return true;
    },
    onPinnedReorderCommit: async (orderedPinnedIds) => {
      if (!(await commitPinnedChipReorder(state, orderedPinnedIds))) return false;
      await reloadTasks();
      return true;
    },
  });
}

function installSyncRefreshListener() {
  if (syncRefreshListenerInstalled) return;
  syncRefreshListenerInstalled = true;
  window.addEventListener('snippets:sync-complete', async (event) => {
    const result = event.detail?.result || {};
    if (!syncResultTouchesTasks(result)) return;
    if (!state.root) return;
    if (anyTaskDirty()) {
      markAllDirtyTaskIssues('Tasks changed during sync. Your unsaved draft is still open and will keep its original revision.');
      return;
    }
    invalidateAllCheckboxCache();
    await reloadAll();
  });
}

function installNativeTaskListener() {
  if (nativeTaskListenerInstalled) return;
  nativeTaskListenerInstalled = true;
  let deferred = null, running = false, requested = false;
  const schedule = (agentChanged = false) => {
    requested ||= agentChanged;
    if (running) return;
    running = true;
    setTimeout(async () => {
      try {
        // A blur is only a wake-up, not a request. Check after blur handlers
        // have started autosave and the next control has received focus.
        while (true) {
          const catchUp = getTaskCatchUp(deferred);
          if (!requested && !catchUp?.ready) break;
          requested = false;
          deferred = await refreshNativeTaskViews(catchUp?.protectedCards);
        }
      } catch (error) {
        showToast('Could not refresh tasks: ' + (error?.message || error), 'error');
      } finally { running = false; }
    }, 0);
  };
  window.addEventListener('agent:content-changed', async (event) => {
    const kinds = ['task', 'checkbox', 'task_link'];
    const {kind, targets, agentSync} = event.detail || {};
    if (!agentSync && ((kind && !kinds.includes(kind)) ||
        (Array.isArray(targets) && !targets.some(target => kinds.includes(target.kind))))) return;
    if (agentSync || Array.isArray(targets)) {
      schedule(true);
    } else if (anyTaskDirty()) {
      markAllDirtyTaskIssues('This task changed elsewhere. Your unsaved draft is still open; the next save will check its original revision.');
    } else {
      invalidateAllCheckboxCache();
      await reloadAll();
    }
  });
  const retry = () => { if (deferred) schedule(); };
  window.addEventListener('focusout', (event) => {
    if (isTaskViewInput(event.target)) retry();
  });
  window.addEventListener('tasks:editing-settled', retry);
}

function isTaskViewInput(element) {
  return state.root?.contains(element) && element?.matches('input, textarea, select, [contenteditable=true]');
}

function isTaskEntryBusy(entry) {
  return !!(entry?.dirtyKeys.size || entry?.pendingCount);
}

function getTaskCatchUp(deferred) {
  if (!deferred) return null;
  const focused = document.activeElement;
  const editing = isTaskViewInput(focused);
  const focusedCard = editing && focused.closest('.task-card')?.dataset.taskId;
  let ready = deferred.fullRender && !editing && !anyTaskDirty();
  const protectedCards = new Set();
  for (const id of deferred.cards) {
    if (String(id) === focusedCard || isTaskEntryBusy(taskEntry(id))) protectedCards.add(id);
    else ready = true;
  }
  return { ready, protectedCards };
}

async function refreshNativeTaskViews(protectedCards) {
  if (!state.root) return null;
  const filter = taskListFilter();
  const [tasks, pinned, all, categories, statuses] = await Promise.all([
    call('list_tasks', filter), call('list_pinned_tasks'),
    call('list_tasks', { category: null, status: null }),
    call('list_task_categories'), call('list_task_statuses'),
  ]);
  const models = new Map([...state.tasks, ...state.pinned, state.selectedTask, ...tasks, ...pinned]
    .filter(Boolean).map(task => [task.id, task]));
  const live = new Set(all.map(task => task.id));
  const staged = await Promise.all([...models.values()].map(async model => {
    if (!live.has(model.id)) return {model, deleted: true};
    try { return {model, row: await stageTaskAggregate(model)}; }
    catch { return {model}; } // Unverified data cannot replace an editor or be treated as deletion.
  }));
  if (JSON.stringify(filter) !== JSON.stringify(taskListFilter())) return null;

  const focused = document.activeElement;
  const editing = isTaskViewInput(focused);
  const blocked = editing || anyTaskDirty();
  const cards = new Set();
  // There are no awaits after adoption: each replacement uses the very same
  // verified snapshot, and protected cards keep both their DOM and witness.
  for (const {model, row, deleted} of staged) {
    const id = model.id;
    if (!row && !deleted) {
      // An inconclusive read must not consume a card's catch-up while it was
      // still protected at dispatch. Once eligible, a failure ends that try.
      if (protectedCards?.has(id)) cards.add(id);
      continue;
    }
    const card = state.root.querySelector(`.task-card[data-task-id="${id}"]`);
    const indexRow = state.root.querySelector(`.tasks-focus-row[data-task-id="${id}"]`);
    const current = taskEntry(id);
    const changed = deleted || (row && (current?.baseline.revision !== row.snapshot.record.revision ||
      current?.baseline.profileId !== row.snapshot.profile_id));
    if (isTaskEntryBusy(current)) {
      if (deleted || (row?.entry === current && row.generation === current.generation &&
          current.baseline.revision !== row.snapshot.record.revision)) {
        markTaskIssue(id, deleted ? 'This task was deleted. Your unsaved draft is still open.'
          : 'This task changed elsewhere. Your unsaved draft is still open; the next save will check its original revision.');
      }
      if (changed && (card || indexRow)) cards.add(id);
      continue;
    }
    if (editing && card?.contains(focused)) {
      if (changed) cards.add(id);
      continue;
    }
    if (deleted) {
      if (blocked) { card?.remove(); indexRow?.remove(); }
      continue;
    }
    if (blocked && !card && !indexRow) continue;
    if (blocked && !changed) continue;
    const adopted = applyStagedTaskAggregate(row);
    // A save can settle after staging but before adoption. Reread only when
    // the staged value differed and the generation guard rejected it.
    if (!adopted && changed) cards.add(id);
    if (blocked && adopted) {
      if (card) card.replaceWith(renderTaskViewCard(adopted.working.model, card.classList.contains('tasks-focus-card')));
      if (indexRow) indexRow.replaceWith(renderFocusRow(adopted.working.model));
    }
  }
  if (!blocked) {
    state.tasks = tasks.filter(task => taskEntry(task.id));
    state.pinned = pinned.filter(task => taskEntry(task.id));
    state.categories = categories;
    state.statuses = statuses;
    state.orphanCatCount = all.filter(task => task.category_id == null).length;
    state.orphanStatusCount = all.filter(task => task.status_id == null).length;
    if (!live.has(state.expandedTaskId)) {
      state.selectedTask = null;
      state.expandedTaskId = null;
    }
    synchronizeTaskModels();
    invalidateAllCheckboxCache();
    renderPinnedStrip();
    renderDropdowns();
    renderLayoutToggle();
    const scroll = state.root.querySelector('#tasks-cards-scroll');
    if (scroll) renderPreparedTaskList(scroll);
  }
  return blocked || cards.size ? { fullRender: blocked, cards } : null;
}

function installAiTaskListener() {
  if (aiTaskListenerInstalled) return;
  aiTaskListenerInstalled = true;
  window.addEventListener('ai:tasks-open', async (event) => {
    if (!state.root) return;
    const detail = event.detail || {};
    try {
      const all = await call('list_tasks', { category: null, status: null });
      const target = all.find(t => (
        (detail.taskUuid && t.uuid === detail.taskUuid)
        || (detail.taskId != null && Number(t.id) === Number(detail.taskId))
        || (detail.title && String(t.title || '').toLowerCase().includes(String(detail.title).toLowerCase()))
      ));
      if (!target) {
        showToast('AI task target not found', 'error');
        return;
      }
      localStorage.setItem('ai.recent_task_uuid', target.uuid);
      await showSelectedTaskInList(target);
    } catch (err) {
      showToast('Failed to open AI task target: ' + err, 'error');
    }
  });
  window.addEventListener('view-history:open', async (event) => {
    if (!state.root) return;
    const detail = event.detail || {};
    if (detail.moduleId !== 'tasks') return;
    try {
      await openTaskFromViewHistory(detail);
    } catch (err) {
      showToast('Failed to restore task view: ' + err, 'error');
    }
  });
}

function syncResultTouchesTasks(result) {
  return syncMapTouchesTasks(result?.pull?.pulled)
    || syncMapTouchesTasks(result?.push?.pushed);
}

function syncMapTouchesTasks(map) {
  if (!map || typeof map !== 'object') return false;
  return Object.entries(map).some(([table, rows]) => (
    TASK_SYNC_TABLES.has(table) && Array.isArray(rows) && rows.length > 0
  ));
}

// ── Layout ──────────────────────────────────────────────────

function buildLayout() {
  const wrap = el('div', { class: 'tasks-wrap' });

  // Header with title + help
  const header = el('div', { class: 'tasks-header' });
  header.appendChild(el('h2', { text: 'Tasks' }));
  header.appendChild(helpButton('Tasks — справка', TASKS_HELP_HTML));

  // Settings gear button
  const gearBtn = document.createElement('button');
  gearBtn.className = 'task-icon-btn';
  gearBtn.title = 'Display settings';
  gearBtn.textContent = '⚙';
  gearBtn.addEventListener('click', (e) => {
    e.stopPropagation();
    openTasksSettings();
  });
  header.appendChild(gearBtn);

  wrap.appendChild(header);

  // Pinned chip strip
  wrap.appendChild(el('div', { id: 'tasks-pinned', class: 'tasks-pinned-chips empty' }));

  // Filter row
  const filterRow = el('div', { class: 'tasks-filter-row' });

  const catGroup = el('div', { class: 'tasks-filter-group' });
  catGroup.appendChild(el('span', { text: 'Category:', class: 'tasks-filter-label' }));
  const catDd = el('div', { id: 'tasks-cat-dropdown' });
  catGroup.appendChild(catDd);
  filterRow.appendChild(catGroup);

  const stGroup = el('div', { class: 'tasks-filter-group' });
  stGroup.appendChild(el('span', { text: 'Status:', class: 'tasks-filter-label' }));
  const stDd = el('div', { id: 'tasks-status-dropdown' });
  stGroup.appendChild(stDd);
  filterRow.appendChild(stGroup);

  filterRow.appendChild(el('div', { class: 'spacer' }));

  const newBtn = document.createElement('button');
  newBtn.className = 'task-editor-btn primary';
  newBtn.textContent = '+ New task';
  newBtn.addEventListener('click', onNewTask);
  filterRow.appendChild(newBtn);

  const modes = el('div', { id: 'tasks-layout-toggle', class: 'tasks-layout-switch' });
  [
    { id: 'one-col', btnId: 'tasks-layout-one', title: 'One column', icon: oneColumnIcon() },
    { id: 'two-col', btnId: 'tasks-layout-two', title: 'Two columns', icon: twoColumnIcon() },
    { id: 'focus', btnId: 'tasks-layout-focus', title: 'Focus view', icon: focusViewIcon() },
  ].forEach(mode => {
    const btn = document.createElement('button');
    btn.id = mode.btnId;
    btn.className = 'tasks-layout-mode';
    btn.type = 'button';
    btn.title = mode.title;
    btn.innerHTML = mode.icon;
    btn.addEventListener('click', () => onSetLayoutMode(mode.id));
    modes.appendChild(btn);
  });
  filterRow.appendChild(modes);

  wrap.appendChild(filterRow);

  // Cards scroll area
  const scroll = el('div', { id: 'tasks-cards-scroll', class: 'tasks-cards-scroll one-col' });
  wrap.appendChild(scroll);

  return wrap;
}

// ── Data loading ────────────────────────────────────────────

async function loadCategories() {
  try {
    state.categories = await call('list_task_categories');
  } catch (e) {
    console.warn('list_task_categories failed:', e);
    state.categories = [];
  }
}

async function loadStatuses() {
  try {
    state.statuses = await call('list_task_statuses');
  } catch (e) {
    console.warn('list_task_statuses failed:', e);
    state.statuses = [];
  }
}

function taskListFilter() {
  return {
    category: state.filter.category === 'all' ? null : state.filter.category,
    status:   state.filter.status === 'all'   ? null : state.filter.status,
  };
}

async function loadTasks() {
  try {
    state.tasks = await call('list_tasks', taskListFilter());
  } catch (e) {
    console.warn('list_tasks failed:', e);
    state.tasks = [];
  }
  // Compute orphan counts from a full-list call so we know whether to
  // show the "None" item in the dropdowns.
  try {
    const all = await call('list_tasks', { category: null, status: null });
    state.orphanCatCount    = all.filter(t => t.category_id == null).length;
    state.orphanStatusCount = all.filter(t => t.status_id   == null).length;
  } catch {
    state.orphanCatCount = 0;
    state.orphanStatusCount = 0;
  }
}

async function loadPinned() {
  try {
    state.pinned = await call('list_pinned_tasks');
  } catch (e) {
    console.warn('list_pinned_tasks failed:', e);
    state.pinned = [];
  }
}

export async function reloadAll() {
  if (anyTaskDirty()) {
    markAllDirtyTaskIssues('Tasks were not reloaded because an unsaved task draft is still open.');
    return false;
  }
  await Promise.all([loadCategories(), loadStatuses()]);
  await loadTasks();
  await loadPinned();
  await renderAll(true);
  return true;
}

export async function reloadTasks() {
  if (anyTaskDirty()) {
    markAllDirtyTaskIssues('Tasks were not reloaded because an unsaved task draft is still open.');
    return false;
  }
  await loadTasks();
  await loadPinned();
  if (!(await preloadTaskAggregates([...state.tasks, ...state.pinned], true))) return false;
  synchronizeTaskModels();
  if (state.expandedTaskId != null) {
    state.selectedTask = findTaskById(state.expandedTaskId)
      || (state.selectedTask && state.selectedTask.id === state.expandedTaskId ? state.selectedTask : null);
  }
  await renderTaskList();
  renderPinnedStrip();
  // Dropdowns may need to show/hide the "None" item as orphan counts change.
  renderDropdowns();
  return true;
}

// ── Render ──────────────────────────────────────────────────

async function renderAll(force = false) {
  if (!(await preloadTaskAggregates([...state.tasks, ...state.pinned], force))) {
    const scroll = state.root.querySelector('#tasks-cards-scroll');
    if (scroll && scroll.childElementCount === 0) {
      scroll.appendChild(el('div', { class: 'tasks-empty', text: 'Tasks could not be opened from a verified snapshot.' }));
    }
    return false;
  }
  synchronizeTaskModels();
  renderPinnedStrip();
  renderDropdowns();
  renderLayoutToggle();
  await renderTaskList();
}

function renderPinnedStrip() {
  const el = state.root.querySelector('#tasks-pinned');
  if (!el) return;
  renderPinnedChips(el, state.pinned, state.categories, (task) => openExpanded(task.id, task));
}

function renderDropdowns() {
  const catEl = state.root.querySelector('#tasks-cat-dropdown');
  const stEl  = state.root.querySelector('#tasks-status-dropdown');
  if (!catEl || !stEl) return;

  renderFilterDropdown(catEl, {
    kind: 'category',
    items: state.categories,
    currentValue: state.filter.category,
    showNone: state.orphanCatCount > 0,
    noneCount: state.orphanCatCount,
    tasks: state.tasks,
    onPick: (val) => {
      if (anyTaskDirty()) {
        markAllDirtyTaskIssues('Filters were not changed because an unsaved task draft is still open.');
        return;
      }
      state.filter.category = val;
      reloadTasks();
    },
  });

  renderFilterDropdown(stEl, {
    kind: 'status',
    items: state.statuses,
    currentValue: state.filter.status,
    showNone: state.orphanStatusCount > 0,
    noneCount: state.orphanStatusCount,
    tasks: state.tasks,
    onPick: (val) => {
      if (anyTaskDirty()) {
        markAllDirtyTaskIssues('Filters were not changed because an unsaved task draft is still open.');
        return;
      }
      state.filter.status = val;
      reloadTasks();
    },
  });
}

function renderLayoutToggle() {
  for (const btn of state.root.querySelectorAll('.tasks-layout-mode')) {
    const mode = btn.id === 'tasks-layout-one'
      ? 'one-col'
      : btn.id === 'tasks-layout-two'
        ? 'two-col'
        : 'focus';
    btn.classList.toggle('active', state.layoutMode === mode);
  }
}

function oneColumnIcon() {
  return `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8">
    <rect x="2" y="2" width="12" height="12" rx="1.5"/>
  </svg>`;
}

function twoColumnIcon() {
  return `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8">
    <rect x="2" y="2" width="12" height="12" rx="1.5"/>
    <line x1="8" y1="2" x2="8" y2="14"/>
  </svg>`;
}

function focusViewIcon() {
  return `<svg viewBox="0 0 18 16" fill="none" stroke="currentColor" stroke-width="1.7">
    <rect x="1.8" y="2" width="14.4" height="12" rx="1.6"/>
    <line x1="7" y1="2" x2="7" y2="14"/>
    <line x1="3.5" y1="5" x2="5.4" y2="5"/>
    <line x1="3.5" y1="8" x2="5.4" y2="8"/>
    <line x1="3.5" y1="11" x2="5.4" y2="11"/>
    <line x1="9.2" y1="5.2" x2="14" y2="5.2"/>
    <line x1="9.2" y1="8" x2="14" y2="8"/>
    <line x1="9.2" y1="10.8" x2="12.4" y2="10.8"/>
  </svg>`;
}

function applyLayoutMode() {
  const scroll = state.root.querySelector('#tasks-cards-scroll');
  if (!scroll) return;
  scroll.classList.remove('one-col', 'two-col', 'focus');
  scroll.classList.add(state.layoutMode);
}

async function renderTaskList({ allowDirtyTaskId = null } = {}) {
  const scroll = state.root.querySelector('#tasks-cards-scroll');
  if (!scroll) return;
  if (anyTaskDirty() && allowDirtyTaskId == null && scroll.childElementCount > 0) {
    markAllDirtyTaskIssues('This view was not redrawn because an unsaved task draft is still open.');
    return false;
  }
  if (!(await preloadTaskAggregates([...state.tasks, ...state.pinned]))) return false;
  synchronizeTaskModels();
  return renderPreparedTaskList(scroll);
}

function renderTaskViewCard(task, focus = false) {
  const card = renderCard(task, {
    expanded: focus ? state.focusCardExpanded : state.expandedTaskId === task.id,
    state,
    onExpandToggle: focus ? async () => {
      state.focusCardExpanded = !state.focusCardExpanded;
      await renderTaskList();
    } : () => toggleExpanded(task.id),
    onTaskReload: () => reloadTasks(),
  });
  if (focus) card.classList.add('tasks-focus-card');
  return card;
}

function renderPreparedTaskList(scroll) {
  scroll.innerHTML = '';
  if (state.layoutMode === 'focus') {
    renderFocusView(scroll);
    recordCurrentTaskView();
    return;
  }
  if (!state.tasks.length) {
    scroll.appendChild(el('div', { class: 'tasks-empty', text: 'No tasks yet. Click "+ New task" to add one.' }));
    return;
  }
  if (state.layoutMode === 'two-col') {
    // Two flex columns: distribute cards to the shorter column for
    // tight packing (no large gaps under short cards like CSS grid).
    const left = el('div', { class: 'tasks-col' });
    const right = el('div', { class: 'tasks-col' });
    scroll.appendChild(left);
    scroll.appendChild(right);

    for (const task of state.tasks) {
      const card = renderTaskViewCard(task);
      // Append to the shorter column
      (left.getBoundingClientRect().height <= right.getBoundingClientRect().height
        ? left : right).appendChild(card);
    }
  } else {
    for (const task of state.tasks) {
      scroll.appendChild(renderTaskViewCard(task));
    }
  }
  recordCurrentTaskView();
  return true;
}

async function preloadTaskAggregates(models, force = false) {
  const unique = new Map((models || []).filter(Boolean).map(model => [Number(model.id), model]));
  let complete = true;
  for (const model of unique.values()) {
    try {
      await loadTaskAggregate(model, { force });
    } catch (error) {
      complete = false;
      showToast('Failed to load task snapshot: ' + (error?.message || error), 'error');
    }
  }
  return complete;
}

function synchronizeTaskModels() {
  state.tasks = state.tasks.map(task => taskModel(task.id, task));
  state.pinned = state.pinned.map(task => taskModel(task.id, task));
  if (state.selectedTask) state.selectedTask = taskModel(state.selectedTask.id, state.selectedTask);
}

function renderFocusView(scroll) {
  ensureFocusSelection();

  const shell = el('div', { class: 'tasks-focus-shell' });
  const left = el('div', { class: 'tasks-focus-list' });
  const right = el('div', { class: 'tasks-focus-detail' });
  shell.appendChild(left);
  shell.appendChild(right);
  scroll.appendChild(shell);

  renderFocusLeftPane(left);
  renderFocusRightPane(right);
}

function findTaskById(id) {
  if (id == null) return null;
  return state.tasks.find(t => t.id === id)
    || state.pinned.find(t => t.id === id)
    || (state.selectedTask && state.selectedTask.id === id ? state.selectedTask : null);
}

function ensureFocusSelection() {
  const current = findTaskById(state.expandedTaskId);
  if (current) {
    state.selectedTask = current;
    return current;
  }
  const first = state.tasks[0] || null;
  state.expandedTaskId = first ? first.id : null;
  state.selectedTask = first;
  return first;
}

function isSelectedOutsideTopFilters() {
  return !!state.expandedTaskId && !state.tasks.some(t => t.id === state.expandedTaskId);
}

function getCategory(task) {
  return state.categories.find(c => c.id === task.category_id) || null;
}

function getStatus(task) {
  return state.statuses.find(s => s.id === task.status_id) || null;
}

function renderFocusLeftPane(left) {
  const tools = el('div', { class: 'tasks-focus-tools' });
  const input = document.createElement('input');
  input.className = 'tasks-focus-search';
  input.type = 'search';
  input.placeholder = 'Search visible tasks...';
  input.value = state.focusSearch;
  input.addEventListener('input', () => {
    state.focusSearch = input.value;
    renderTaskList();
  });
  tools.appendChild(input);
  tools.appendChild(el('span', { class: 'tasks-focus-count', text: String(getFocusVisibleTasks().length) }));
  left.appendChild(tools);

  const visible = getFocusVisibleTasks();
  if (!state.tasks.length) {
    left.appendChild(el('div', { class: 'tasks-focus-empty', text: 'No tasks match the current filters.' }));
    return;
  }
  if (!visible.length) {
    left.appendChild(el('div', { class: 'tasks-focus-empty', text: 'No visible tasks match search.' }));
    return;
  }

  for (const task of visible) {
    left.appendChild(renderFocusRow(task));
  }
}

function getFocusVisibleTasks() {
  const q = state.focusSearch.trim().toLowerCase();
  if (!q) return state.tasks;
  return state.tasks.filter(t => String(t.title || '').toLowerCase().includes(q));
}

function renderFocusRow(task) {
  const row = el('button', { class: 'tasks-focus-row' });
  row.type = 'button';
  row.dataset.taskId = String(task.id);
  row.classList.toggle('active', state.expandedTaskId === task.id);

  const cat = getCategory(task);
  const st = getStatus(task);

  const bar = el('span', { class: 'tasks-focus-cat-bar' });
  if (cat) bar.style.background = cat.color;
  row.appendChild(bar);

  const dot = el('span', { class: 'tasks-focus-status-dot' });
  if (st) dot.style.background = st.color;
  row.appendChild(dot);

  row.appendChild(el('span', { class: 'tasks-focus-row-title', text: task.title || '(untitled)' }));
  if (task.is_pinned) row.appendChild(el('span', { class: 'tasks-focus-pin', text: '📌' }));

  row.addEventListener('click', async () => {
    if (anyTaskDirty() && Number(state.expandedTaskId) !== Number(task.id)) {
      markAllDirtyTaskIssues('Finish or discard the unsaved task draft before opening another task.');
      return;
    }
    await loadTaskAggregate(task, { force: true });
    state.expandedTaskId = task.id;
    state.selectedTask = taskModel(task.id, task);
    state.focusCardExpanded = false;
    await renderTaskList();
  });
  return row;
}

function renderFocusRightPane(right) {
  const selected = findTaskById(state.expandedTaskId);
  if (!selected) {
    const text = state.tasks.length
      ? 'Select a task from the list.'
      : 'No tasks match the current filters.';
    right.appendChild(el('div', { class: 'tasks-focus-detail-empty', text }));
    return;
  }

  state.selectedTask = selected;

  if (isSelectedOutsideTopFilters()) {
    const banner = el('div', { class: 'tasks-focus-outside-banner' });
    banner.appendChild(el('span', { text: 'Opened from pinned chips. This task is outside current filters.' }));
    const showBtn = document.createElement('button');
    showBtn.className = 'task-editor-btn tasks-focus-show-in-list';
    showBtn.type = 'button';
    showBtn.textContent = 'Show in list';
    showBtn.addEventListener('click', async () => showSelectedTaskInList(selected));
    banner.appendChild(showBtn);
    right.appendChild(banner);
  }
  right.appendChild(renderTaskViewCard(selected, true));
}

async function showSelectedTaskInList(task) {
  if (anyTaskDirty() && Number(state.expandedTaskId) !== Number(task.id)) {
    markAllDirtyTaskIssues('Finish or discard the unsaved task draft before navigating away.');
    return false;
  }
  await loadTaskAggregate(task, { force: true });
  task = taskModel(task.id, task);
  state.filter.category = task.category_id == null ? 'none' : String(task.category_id);
  state.filter.status = task.status_id == null ? 'none' : String(task.status_id);
  state.expandedTaskId = task.id;
  state.selectedTask = task;
  state.focusCardExpanded = false;
  state.focusSearch = '';
  await reloadTasks();
  recordCurrentTaskView();
  return true;
}

// ── Expand / collapse ───────────────────────────────────────

async function toggleExpanded(id) {
  const openingRestoredDraft = state.expandedTaskId !== id && taskIsDirty(id);
  if (anyTaskDirty() && !openingRestoredDraft) {
    markAllDirtyTaskIssues('Finish or discard the unsaved task draft before changing the task view.');
    return false;
  }
  if (state.expandedTaskId !== id) {
    const task = findTaskById(id);
    if (task) await loadTaskAggregate(task, { force: true });
    synchronizeTaskModels();
  }
  state.expandedTaskId = state.expandedTaskId === id ? null : id;
  return renderTaskList({ allowDirtyTaskId: openingRestoredDraft ? id : null });
}

export async function openExpanded(id, taskSnapshot = null) {
  const openingRestoredDraft = Number(state.expandedTaskId) !== Number(id) && taskIsDirty(id);
  if (anyTaskDirty() && Number(state.expandedTaskId) !== Number(id) && !openingRestoredDraft) {
    markAllDirtyTaskIssues('Finish or discard the unsaved task draft before opening another task.');
    return false;
  }
  const source = taskSnapshot || findTaskById(id);
  if (source) await loadTaskAggregate(source, { force: true });
  synchronizeTaskModels();
  state.expandedTaskId = id;
  if (source) state.selectedTask = taskModel(id, source);
  if (taskSnapshot?.uuid) localStorage.setItem('ai.recent_task_uuid', taskSnapshot.uuid);
  if (state.layoutMode === 'focus') {
    state.focusCardExpanded = false;
    await renderTaskList({ allowDirtyTaskId: openingRestoredDraft ? id : null });
    recordCurrentTaskView();
    return true;
  }
  await renderTaskList({ allowDirtyTaskId: openingRestoredDraft ? id : null });
  recordCurrentTaskView();
  // Ensure card is scrolled into view.
  setTimeout(() => {
    const card = state.root.querySelector(`[data-task-id="${id}"]`);
    if (card) card.scrollIntoView({ behavior: 'smooth', block: 'center' });
  }, 50);
  return true;
}

async function openTaskFromViewHistory(detail) {
  let target = null;
  if (detail.objectId != null) {
    target = findTaskById(Number(detail.objectId));
  }
  if (!target) {
    const all = await call('list_tasks', { category: null, status: null });
    target = all.find(task => (
      (detail.objectUuid && task.uuid === detail.objectUuid)
      || (detail.objectId != null && Number(task.id) === Number(detail.objectId))
      || (detail.title && String(task.title || '') === String(detail.title))
    )) || null;
  }
  if (!target) {
    showToast('Task from history was deleted', 'error');
    return;
  }
  await showSelectedTaskInList(target);
}

function recordCurrentTaskView() {
  if (!state.root || window.__keyboardHelperActiveTab !== 'tasks') return;
  if (state.expandedTaskId == null) return;
  const task = findTaskById(state.expandedTaskId) || state.selectedTask;
  if (!task) return;
  window.dispatchEvent(new CustomEvent('view-history:record', {
    detail: {
      key: `task:${task.uuid || task.id}`,
      moduleId: 'tasks',
      objectType: 'task',
      objectId: task.id,
      objectUuid: task.uuid || null,
      title: task.title || '(untitled)',
      label: 'Tasks',
      icon: '✅',
      detail: {},
    },
  }));
}

// ── Actions ─────────────────────────────────────────────────

async function onNewTask() {
  if (anyTaskDirty()) {
    markAllDirtyTaskIssues('Finish or discard the unsaved task draft before creating another task.');
    return;
  }
  try {
    const catId = state.filter.category !== 'all' && state.filter.category !== 'none'
      ? parseInt(state.filter.category, 10)
      : null;
    const stId = state.filter.status !== 'all' && state.filter.status !== 'none'
      ? parseInt(state.filter.status, 10)
      : null;
    const t = await call('create_task', {
      title: 'New task',
      categoryId: catId,
      statusId: stId,
    });
    const created = registerCreatedTask(t);
    state.expandedTaskId = t.id;
    state.selectedTask = created.working.model;
    state.focusCardExpanded = state.layoutMode !== 'focus';
    await reloadTasks();
  } catch (e) {
    showToast('Failed to create task: ' + e, 'error');
  }
}

async function onSetLayoutMode(mode) {
  if (!['one-col', 'two-col', 'focus'].includes(mode)) return;
  if (anyTaskDirty()) {
    markAllDirtyTaskIssues('Layout was not changed because an unsaved task draft is still open.');
    return;
  }
  const wasFocus = state.layoutMode === 'focus';
  state.layoutMode = mode;
  if (mode === 'focus') {
    ensureFocusSelection();
    if (!wasFocus) state.focusCardExpanded = false;
  }
  applyLayoutMode();
  renderLayoutToggle();
  await renderTaskList();
  try {
    await call('set_setting', { key: 'tasks_layout_mode', value: state.layoutMode });
  } catch { /* non-fatal */ }
}

async function openTasksSettings() {
  // Read current values
  const root = document.documentElement;
  const currentCbFont = parseInt(
    getComputedStyle(root).getPropertyValue('--task-cb-font-size')
  ) || 13;

  let currentMaxItems = 10;
  try {
    const s = await call('get_setting', { key: 'tasks_card_max_checkboxes' });
    if (s) currentMaxItems = Math.max(3, parseInt(s, 10) || 10);
  } catch { /* default */ }
  await loadCollapsedLinkSettings();
  const currentCollapsedLinks = { ...state.collapsedLinks };

  const body = document.createElement('div');
  body.innerHTML = `
    <div style="display:flex;flex-direction:column;gap:14px">
      <div>
        <label style="display:flex;justify-content:space-between;align-items:baseline;color:var(--text)">
          <span>Checkbox font size</span>
          <span id="tasks-set-cb-val" style="font-family:'JetBrains Mono',monospace;color:var(--text-muted)">${currentCbFont}px</span>
        </label>
        <input id="tasks-set-cb" type="range" min="10" max="20" value="${currentCbFont}" style="width:100%;margin-top:4px" />
      </div>
      <div>
        <label style="display:flex;justify-content:space-between;align-items:baseline;color:var(--text)">
          <span>Max visible checkboxes (collapsed card)</span>
          <span id="tasks-set-max-val" style="font-family:'JetBrains Mono',monospace;color:var(--text-muted)">${currentMaxItems}</span>
        </label>
        <input id="tasks-set-max" type="range" min="3" max="20" value="${currentMaxItems}" style="width:100%;margin-top:4px" />
      </div>
      <div style="border:1px solid var(--border);border-radius:6px;padding:10px;background:var(--bg-secondary)">
        <div style="font-weight:700;color:var(--text);margin-bottom:8px">Collapsed links</div>
        <label style="display:flex;align-items:center;gap:8px;color:var(--text);font-size:12px;margin-bottom:10px">
          <input id="tasks-set-links-enabled" type="checkbox" ${currentCollapsedLinks.enabled ? 'checked' : ''} />
          <span>Show links in collapsed cards</span>
        </label>
        <label style="display:flex;flex-direction:column;gap:4px;color:var(--text);font-size:12px;margin-bottom:10px">
          <span>Link chip marker</span>
          <select id="tasks-set-link-marker" class="task-editor-input" style="max-width:260px">
            ${TASK_LINK_MARKER_OPTIONS.map(option => `
              <option value="${escapeAttr(option.value)}" ${option.value === currentCollapsedLinks.marker ? 'selected' : ''}>
                ${escapeHtml(option.value)} ${escapeHtml(option.label)}
              </option>
            `).join('')}
          </select>
        </label>
        <label style="display:flex;align-items:center;justify-content:space-between;gap:10px;color:var(--text);font-size:12px">
          <span>Link chip color</span>
          <input id="tasks-set-link-color" type="color" value="${escapeAttr(currentCollapsedLinks.color)}" />
        </label>
      </div>
      <div style="font-size:11px;color:var(--text-muted);font-style:italic">
        Changes apply immediately and persist across sessions.
      </div>
    </div>
  `;

  const cbSlider = body.querySelector('#tasks-set-cb');
  const cbVal = body.querySelector('#tasks-set-cb-val');
  const maxSlider = body.querySelector('#tasks-set-max');
  const maxVal = body.querySelector('#tasks-set-max-val');
  const linksEnabled = body.querySelector('#tasks-set-links-enabled');
  const linkMarker = body.querySelector('#tasks-set-link-marker');
  const linkColor = body.querySelector('#tasks-set-link-color');
  const initialCb = currentCbFont;
  const initialMax = currentMaxItems;

  cbSlider.addEventListener('input', () => {
    cbVal.textContent = cbSlider.value + 'px';
    root.style.setProperty('--task-cb-font-size', cbSlider.value + 'px');
  });
  maxSlider.addEventListener('input', () => {
    maxVal.textContent = maxSlider.value;
    // Live-update max-height on visible collapsed card bodies
    for (const bodyEl of document.querySelectorAll('.task-card-body')) {
      bodyEl.style.maxHeight = (parseInt(maxSlider.value) * 26 + 12) + 'px';
    }
  });

  showModal({
    title: 'Tasks — display settings',
    body,
    onConfirm: async () => {
      const cb = parseInt(cbSlider.value);
      const mx = parseInt(maxSlider.value);
      try {
        await call('set_setting', { key: 'tasks_checkbox_font_size', value: String(cb) });
        await call('set_setting', { key: 'tasks_card_max_checkboxes', value: String(mx) });
        const nextCollapsedLinks = {
          enabled: !!linksEnabled.checked,
          marker: normalizeTaskLinkMarker(linkMarker.value),
          color: normalizeTaskLinkColor(linkColor.value),
        };
        await call('set_setting', {
          key: 'tasks_collapsed_links_enabled',
          value: nextCollapsedLinks.enabled ? 'true' : 'false',
        });
        await call('set_setting', {
          key: 'tasks_collapsed_link_marker',
          value: nextCollapsedLinks.marker,
        });
        await call('set_setting', {
          key: 'tasks_collapsed_link_color',
          value: nextCollapsedLinks.color,
        });
        state.collapsedLinks = nextCollapsedLinks;
        root.style.setProperty('--task-cb-font-size', cb + 'px');
        await renderTaskList();
        showToast('Saved', 'success');
      } catch (e) {
        showToast('Failed to save: ' + e, 'error');
      }
    },
    onCancel: () => {
      root.style.setProperty('--task-cb-font-size', initialCb + 'px');
      for (const bodyEl of document.querySelectorAll('.task-card-body')) {
        bodyEl.style.maxHeight = (initialMax * 26 + 12) + 'px';
      }
    },
  });
}

const TASK_LINK_MARKER_OPTIONS = [
  { value: '⛓', label: 'Chain' },
  { value: '⇱', label: 'Open corner' },
  { value: '⌘', label: 'Command link' },
  { value: '◈', label: 'Diamond resource' },
  { value: '⌁', label: 'Link path' },
];

async function loadCollapsedLinkSettings() {
  let enabled = false;
  let marker = '◈';
  let color = '#3fb950';
  try {
    const rawEnabled = await call('get_setting', { key: 'tasks_collapsed_links_enabled' });
    enabled = rawEnabled === 'true' || rawEnabled === '1';
  } catch { /* default */ }
  try {
    marker = normalizeTaskLinkMarker(await call('get_setting', { key: 'tasks_collapsed_link_marker' }));
  } catch { /* default */ }
  try {
    color = normalizeTaskLinkColor(await call('get_setting', { key: 'tasks_collapsed_link_color' }));
  } catch { /* default */ }
  state.collapsedLinks = { enabled, marker, color };
}

function normalizeTaskLinkMarker(value) {
  const raw = String(value || '').trim();
  return TASK_LINK_MARKER_OPTIONS.some(option => option.value === raw) ? raw : '◈';
}

function normalizeTaskLinkColor(value) {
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

function escapeAttr(value) {
  return escapeHtml(value);
}

// ── DOM helper ──────────────────────────────────────────────

export function el(tag, opts = {}) {
  const e = document.createElement(tag);
  if (opts.class) e.className = opts.class;
  if (opts.text != null) e.textContent = opts.text;
  if (opts.id) e.id = opts.id;
  if (opts.style) e.setAttribute('style', opts.style);
  if (opts.title) e.title = opts.title;
  if (opts.html != null) e.innerHTML = opts.html;
  return e;
}
