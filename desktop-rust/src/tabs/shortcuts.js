import { call } from '../tauri-api.js';
import { createSearchBar } from '../components/search-bar.js';
import { showModal } from '../components/modal.js';
import { showToast } from '../components/toast.js';
import { marked } from '../lib/marked.min.js';
import { attachToolbar } from '../components/md-toolbar.js';
import { enhanceMarkdownFigures } from '../components/markdown-figures.js';
import { installWrappedChipDnd } from '../components/wrapped-chip-dnd.js';
import { openShareLinkModal } from '../components/share-link-modal.js';
import {
  baselineFromDraft,
  baselineFromSnapshot,
  committedSnapshot,
  draftEnvelope,
  draftMatchesIdentity,
  errorMessage,
  expectedRevision,
  expectedRevisions,
  queueContentRefresh,
  readContentSnapshot,
} from '../content-revisions.js';

let shortcuts = [];
let allShortcuts = [];
let pinnedSnippetBaselines = new Map();
let selectedIndex = -1;
let listEl = null;
let detailEl = null;
let currentQuery = '';
let fontSize = 14;
let listWidth = 260;
let detailTab = 'code'; // 'code' | 'description' | 'links' | 'note' | 'related'
let expandedCard = null; // index of expanded card in list
let expandHeight = 4; // multiplier for expanded height
let obsidianConfigured = false;
let tags = [];
let selectedTagId = null;
let topPanelsEl = null;
let tagsPanelEl = null;
let pinnedPanelEl = null;
let searchInputEl = null;
let searchScopeButtonEl = null;
let sortButtonEl = null;
let tagsToggleButtonEl = null;
let pinnedToggleButtonEl = null;
let sortMode = 'name';
let sortMenuDocClick = null;
let searchScope = 'name';
let showTagsPanel = true;
let showPinnedPanel = false;
let snippetHistoryBack = [];
let snippetHistoryForward = [];
let historyPopoverDocClick = null;
const KEY_CLOUD_CACHE_KEY = 'snippet_key_cloud_cache_v4';
const KEY_CLOUD_CACHE_SCHEMA = 4;
const KEY_CLOUD_ALGORITHM_KEY = 'snippet_key_cloud_algorithm';
const KEY_CLOUD_ALGORITHMS = new Set(['dense', 'fast']);
const SNIPPETS_SORT_SETTING_KEY = 'snippets_sort_mode';
const SNIPPET_SORT_MODES = new Set(['name', 'modified']);
const SNIPPETS_PANEL_SETTING_KEY = 'snippets_panel_mode';
const SNIPPET_PANEL_MODES = new Set(['tags', 'pinned']);
const SNIPPETS_SEARCH_SCOPE_SETTING_KEY = 'snippets_search_scope';
const SNIPPET_SEARCH_SCOPES = new Set(['name', 'full']);
const SNIPPETS_SHOW_TAGS_SETTING_KEY = 'snippets_show_tags_panel';
const SNIPPETS_SHOW_PINNED_SETTING_KEY = 'snippets_show_pinned_panel';
const SNIPPET_HISTORY_BRANCH_LIMIT = 10;
const SNIPPET_NEW_DRAFT_KEY = 'snippet_editor_draft_new_v1';
const SNIPPET_EDIT_DRAFT_PREFIX = 'snippet_editor_draft_edit_v1_';
const SNIPPET_RECOVERY_DRAFT_PREFIX = 'snippet_editor_draft_recovery_v1_';
let keyCloudAlgorithm = readKeyCloudAlgorithm();
let keyCloudCache = null;
let keyCloudBuildPromise = null;
let keyCloudBuildFingerprint = '';
let keyCloudBuildSeq = 0;
let keyCloudProgress = { status: 'idle', percent: 0, message: '' };
const keyCloudProgressListeners = new Set();
let aiSnippetListenerInstalled = false;
let snippetContentListenerInstalled = false;
let activeSnippetEditor = null;

export async function init(container) {
  activeSnippetEditor = null;
  container.innerHTML = '';
  container.style.cssText = 'display:flex;flex-direction:column;flex:1;height:100%;overflow:hidden;padding:0';

  // Load font size settings (snippets-specific overrides global)
  try {
    const globalFs = await call('get_setting', { key: 'font_size' });
    const snippetsFs = await call('get_setting', { key: 'snippets_font_size' });
    fontSize = parseInt(snippetsFs || globalFs) || 14;
    const lw = await call('get_setting', { key: 'snippets_left_width' });
    if (lw) listWidth = parseInt(lw) || 260;
    const eh = await call('get_setting', { key: 'snippet_expand_multiplier' });
    if (eh) expandHeight = parseInt(eh) || 4;
    sortMode = normalizeSnippetSortMode(await call('get_setting', { key: SNIPPETS_SORT_SETTING_KEY }));
    searchScope = normalizeSnippetSearchScope(await call('get_setting', { key: SNIPPETS_SEARCH_SCOPE_SETTING_KEY }));
    const legacyPanelMode = normalizeSnippetPanelMode(await call('get_setting', { key: SNIPPETS_PANEL_SETTING_KEY }));
    const showTagsSetting = await call('get_setting', { key: SNIPPETS_SHOW_TAGS_SETTING_KEY });
    const showPinnedSetting = await call('get_setting', { key: SNIPPETS_SHOW_PINNED_SETTING_KEY });
    showTagsPanel = showTagsSetting === null || showTagsSetting === undefined
      ? legacyPanelMode !== 'pinned'
      : String(showTagsSetting) !== '0';
    showPinnedPanel = showPinnedSetting === null || showPinnedSetting === undefined
      ? legacyPanelMode === 'pinned'
      : String(showPinnedSetting) === '1';
  } catch {}

  // Header row: search + add button (fixed)
  const header = document.createElement('div');
  header.style.cssText = 'display:flex;gap:8px;align-items:center;padding:8px 12px;border-bottom:1px solid var(--border);background:var(--bg-secondary);flex-shrink:0';

  const searchBar = createSearchBar(onSearch);
  searchInputEl = searchBar.querySelector('input');
  searchBar.style.flex = '1';
  searchBar.style.marginBottom = '0';
  header.appendChild(searchBar);

  searchScopeButtonEl = document.createElement('button');
  searchScopeButtonEl.type = 'button';
  searchScopeButtonEl.className = 'snippet-search-scope-button';
  searchScopeButtonEl.addEventListener('click', () => setSnippetSearchScope(searchScope === 'name' ? 'full' : 'name'));
  updateSnippetSearchScopeButton();
  header.appendChild(searchScopeButtonEl);

  sortButtonEl = document.createElement('button');
  sortButtonEl.type = 'button';
  sortButtonEl.className = 'snippet-sort-button';
  sortButtonEl.addEventListener('click', (e) => {
    e.stopPropagation();
    toggleSnippetSortMenu(sortButtonEl);
  });
  updateSnippetSortButton();
  header.appendChild(sortButtonEl);

  tagsToggleButtonEl = createSnippetPanelToggle('tags', '#', 'Show tags panel', () => {
    setSnippetPanelVisibility('tags', !showTagsPanel);
  });
  pinnedToggleButtonEl = createSnippetPanelToggle('pinned', '📌', 'Show pinned snippets panel', () => {
    setSnippetPanelVisibility('pinned', !showPinnedPanel);
  });
  header.appendChild(tagsToggleButtonEl);
  header.appendChild(pinnedToggleButtonEl);
  updateSnippetPanelToggles();

  const keyCloudBtn = document.createElement('button');
  keyCloudBtn.textContent = 'Key Cloud';
  keyCloudBtn.title = 'Key Cloud';
  keyCloudBtn.style.cssText = 'height:32px;padding:0 12px;font-size:12px;white-space:nowrap';
  keyCloudBtn.addEventListener('click', openKeyCloudModal);
  header.appendChild(keyCloudBtn);

  const addBtn = document.createElement('button');
  addBtn.textContent = '+';
  addBtn.title = 'Add shortcut';
  addBtn.style.cssText = 'min-width:32px;height:32px;padding:0;font-size:18px';
  addBtn.addEventListener('click', () => openNewSnippetEditor());
  header.appendChild(addBtn);

  container.appendChild(header);

  // Optional tag/pinned panels
  topPanelsEl = document.createElement('div');
  topPanelsEl.className = 'snippet-top-panels';
  container.appendChild(topPanelsEl);

  // Two-panel layout (fills remaining space)
  const panels = document.createElement('div');
  panels.style.cssText = 'display:flex;flex:1;overflow:hidden';

  // Left panel: name list (independent scroll)
  listEl = document.createElement('div');
  listEl.style.cssText = `width:${listWidth}px;min-width:180px;overflow-y:auto;border-right:1px solid var(--border);flex-shrink:0`;

  // Right panel: detail view (fixed layout, internal scrolls)
  detailEl = document.createElement('div');
  detailEl.style.cssText = 'flex:1;display:flex;flex-direction:column;overflow:hidden';

  panels.appendChild(listEl);
  panels.appendChild(detailEl);
  container.appendChild(panels);

  // Keyboard navigation
  document.addEventListener('keydown', onKeydown);
  installAiSnippetListener();
  installSnippetContentListener();

  loadShortcuts();
}

async function onSearch(query) {
  currentQuery = query;
  selectedIndex = -1;
  await loadShortcuts();
}

async function applyKeySearch(key) {
  currentQuery = key;
  selectedTagId = null;
  selectedIndex = -1;
  detailTab = 'code';
  if (searchInputEl) searchInputEl.value = key;
  await loadShortcuts();
}

async function loadShortcuts() {
  try {
    const previousSelectedKey = getSelectedShortcutKey();

    // Check obsidian configuration
    try {
      const obsPath = await call('get_setting', { key: 'obsidian_vaults_path' });
      obsidianConfigured = !!(obsPath && obsPath.trim());
    } catch { obsidianConfigured = false; }

    // Load tags
    try {
      tags = sortSnippetTags(await call('list_snippet_tags'));
    } catch { tags = []; }

    const listedShortcuts = await call('list_shortcuts');
    const pinnedSnapshots = await Promise.all(
      listedShortcuts
        .filter(shortcut => shortcut?.is_pinned)
        .map(shortcut => readContentSnapshot('snippet', shortcut))
    );
    const canonicalPinned = new Map(
      pinnedSnapshots.map(snapshot => [Number(snapshot.model.id), snapshot.model])
    );
    pinnedSnippetBaselines = new Map(
      pinnedSnapshots.map(snapshot => [Number(snapshot.model.id), baselineFromSnapshot(snapshot)])
    );
    allShortcuts = listedShortcuts.map(shortcut => (
      canonicalPinned.get(Number(shortcut.id)) || shortcut
    ));
    renderSnippetTopPanel();
    refreshKeyCloudCacheInBackground();

    if (selectedTagId !== null && !tags.some(tag => Number(tag.id) === Number(selectedTagId))) {
      selectedTagId = null;
    }
    shortcuts = allShortcuts
      .filter(shortcut => matchesSelectedSnippetTag(shortcut))
      .filter(shortcut => matchesSnippetSearch(shortcut, currentQuery, searchScope));
    applyShortcutSort(previousSelectedKey);
    renderList();
    renderDetail();
    return true;
  } catch (err) {
    showToast('Failed to load shortcuts: ' + err, 'error');
    return false;
  }
}

function installAiSnippetListener() {
  if (aiSnippetListenerInstalled) return;
  aiSnippetListenerInstalled = true;
  window.addEventListener('ai:snippets-open', async (event) => {
    try {
      await openSnippetFromAi(event.detail || {});
    } catch (err) {
      showToast('Failed to open AI snippet target: ' + err, 'error');
    }
  });
  window.addEventListener('ai:snippets-search', async (event) => {
    const query = String(event.detail?.query || '').trim();
    currentQuery = query;
    selectedTagId = null;
    selectedIndex = -1;
    detailTab = 'code';
    if (searchInputEl) searchInputEl.value = query;
    await loadShortcuts();
  });
  window.addEventListener('view-history:open', async (event) => {
    const detail = event.detail || {};
    if (detail.moduleId !== 'shortcuts') return;
    try {
      await openSnippetFromViewHistory(detail);
    } catch (err) {
      showToast('Failed to restore snippet view: ' + err, 'error');
    }
  });
}

function installSnippetContentListener() {
  if (snippetContentListenerInstalled) return;
  snippetContentListenerInstalled = true;
  const refresh = async (event) => {
    const editor = activeSnippetEditor;
    const targets = event.detail?.targets;
    const broad = event.detail?.agentSync === true;
    const native = broad || Array.isArray(targets);
    if (!broad && Array.isArray(targets) && !targets.some(target => target.kind === 'snippet')) return;
    if (native && editor && (!editor.identity.uuid ||
        (!broad && !targets.some(target => target.kind === 'snippet' && target.uuid === editor.identity.uuid)))) {
      await loadShortcuts();
      return;
    }
    if (editor) {
      return queueContentRefresh(editor.refreshQueue, () => refreshEditor(editor.refreshQueue, native, () => refresh(event)));
    }
    await loadShortcuts();
  };
  const refreshEditor = async (queue, native, retry) => {
    const editor = activeSnippetEditor;
    if (editor?.refreshQueue !== queue) return;
    if (editor.isDirty() && !native) {
      editor.showConflict('This snippet changed elsewhere. Your draft is still open; save will check the original revision.');
      return;
    }
    let snapshot;
    try {
      snapshot = await readContentSnapshot('snippet', native ? { uuid: editor.identity.uuid } : editor.identity);
    } catch (err) {
      if (activeSnippetEditor !== editor) return;
      if (['deleted', 'not_found'].includes(err?.code) && await loadShortcuts() &&
          activeSnippetEditor === editor && !allShortcuts.some(snippet => snippet.uuid === editor.identity.uuid)) {
        if (editor.isDirty()) editor.showConflict('This snippet was deleted. Your unsaved draft is still open; copy its contents before closing.');
        else editor.closeClean();
        return;
      }
      if (activeSnippetEditor === editor) editor.showConflict('Failed to refresh this snippet: ' + errorMessage(err));
      return;
    }
    if (activeSnippetEditor !== editor) return;
    if (native && editor.matchesSnapshot(snapshot)) {
      await loadShortcuts();
      return;
    }
    if (editor.isDirty()) {
      editor.showConflict('This snippet changed elsewhere. Your draft is still open; save will check the original revision.');
      return;
    }
    await editor.refreshFromSnapshot(snapshot, retry);
  };
  window.addEventListener('snippets:sync-complete', refresh);
  window.addEventListener('agent:content-changed', refresh);
  window.addEventListener('resolution:shortcuts', refresh);
}

async function ensureShortcutsForAi() {
  if (!allShortcuts.length) await loadShortcuts();
}

async function openSnippetFromAi(detail) {
  await ensureShortcutsForAi();
  let target = null;
  if (detail.snippetUuid) {
    target = allShortcuts.find(s => s.uuid === detail.snippetUuid);
  }
  const query = String(detail.query || '').trim().toLowerCase();
  if (!target && query) {
    target = allShortcuts.find(s => (
      String(s.name || '').toLowerCase().includes(query)
      || String(s.value || '').toLowerCase().includes(query)
      || String(s.description || '').toLowerCase().includes(query)
    ));
  }
  if (!target) {
    showToast('AI snippet target not found', 'error');
    return;
  }
  await openShortcutById(target.id);
}

async function openSnippetFromViewHistory(detail) {
  await ensureShortcutsForAi();
  let target = null;
  if (detail.objectUuid) {
    target = allShortcuts.find(shortcut => shortcut.uuid === detail.objectUuid);
  }
  if (!target && detail.objectId != null) {
    target = allShortcuts.find(shortcut => Number(shortcut.id) === Number(detail.objectId));
  }
  if (!target) {
    showToast('Snippet from history was deleted', 'error');
    return;
  }
  await openShortcutById(target.id, {
    pushHistory: false,
    tab: detail.detail?.detailTab || detail.detail?.tab || 'code',
    preserveFilters: false,
  });
}

function captureCurrentHistoryEntry() {
  if (selectedIndex < 0 || selectedIndex >= shortcuts.length) return null;
  const shortcut = shortcuts[selectedIndex];
  if (!shortcut) return null;
  return {
    id: shortcut.id,
    name: shortcut.name || '(untitled)',
    tab: detailTab || 'code',
  };
}

function sameHistoryEntry(a, b) {
  return !!a && !!b && Number(a.id) === Number(b.id);
}

function pushSnippetHistoryEntry(stack, entry) {
  if (!entry) return;
  if (sameHistoryEntry(stack[stack.length - 1], entry)) return;
  stack.push(entry);
  if (stack.length > 100) stack.splice(0, stack.length - 100);
}

function getFullSnippetHistoryBranch() {
  const current = captureCurrentHistoryEntry();
  const forwardChronological = [...snippetHistoryForward].reverse();
  const entries = current
    ? [...snippetHistoryBack, current, ...forwardChronological]
    : [...snippetHistoryBack, ...forwardChronological];
  const currentIndex = current ? snippetHistoryBack.length : -1;
  return { entries, currentIndex };
}

function getVisibleSnippetHistoryBranch() {
  const { entries, currentIndex } = getFullSnippetHistoryBranch();
  if (currentIndex < 0 || entries.length <= SNIPPET_HISTORY_BRANCH_LIMIT) {
    return entries.map((entry, index) => ({ entry, branchIndex: index, current: index === currentIndex }));
  }

  const backCount = currentIndex;
  const forwardCount = entries.length - currentIndex - 1;
  let forwardTake = Math.min(forwardCount, Math.floor((SNIPPET_HISTORY_BRANCH_LIMIT - 1) / 2));
  let backTake = Math.min(backCount, SNIPPET_HISTORY_BRANCH_LIMIT - 1 - forwardTake);
  forwardTake = Math.min(forwardCount, SNIPPET_HISTORY_BRANCH_LIMIT - 1 - backTake);
  const start = currentIndex - backTake;
  const end = currentIndex + forwardTake + 1;
  return entries.slice(start, end).map((entry, offset) => {
    const branchIndex = start + offset;
    return { entry, branchIndex, current: branchIndex === currentIndex };
  });
}

function closeSnippetHistoryPopover() {
  for (const popover of document.querySelectorAll('.snippet-history-popover')) {
    popover.remove();
  }
  if (historyPopoverDocClick) {
    document.removeEventListener('click', historyPopoverDocClick);
    historyPopoverDocClick = null;
  }
}

async function navigateSnippetHistoryBack() {
  if (snippetHistoryBack.length === 0) return;
  await jumpToSnippetHistoryEntry(snippetHistoryBack.length - 1);
}

async function navigateSnippetHistoryForward() {
  if (snippetHistoryForward.length === 0) return;
  await jumpToSnippetHistoryEntry(snippetHistoryBack.length + 1);
}

async function jumpToSnippetHistoryEntry(branchIndex) {
  const { entries, currentIndex } = getFullSnippetHistoryBranch();
  if (branchIndex === currentIndex || branchIndex < 0 || branchIndex >= entries.length) {
    closeSnippetHistoryPopover();
    return;
  }

  const target = entries[branchIndex];
  if (!allShortcuts.some(shortcut => Number(shortcut.id) === Number(target.id))) {
    snippetHistoryBack = snippetHistoryBack.filter(entry => Number(entry.id) !== Number(target.id));
    snippetHistoryForward = snippetHistoryForward.filter(entry => Number(entry.id) !== Number(target.id));
    closeSnippetHistoryPopover();
    showToast('Snippet from history was deleted', 'error');
    renderDetail();
    return;
  }

  snippetHistoryBack = entries.slice(0, branchIndex);
  snippetHistoryForward = entries.slice(branchIndex + 1).reverse();
  closeSnippetHistoryPopover();
  await openShortcutById(target.id, { pushHistory: false, tab: target.tab || 'code', preserveFilters: true });
}

function toggleSnippetHistoryPopover(anchor) {
  if (document.querySelector('.snippet-history-popover')) {
    closeSnippetHistoryPopover();
    return;
  }
  openSnippetHistoryPopover(anchor);
}

function openSnippetHistoryPopover(anchor) {
  closeSnippetHistoryPopover();
  const items = getVisibleSnippetHistoryBranch();
  if (items.length === 0) return;

  const popover = document.createElement('div');
  popover.className = 'snippet-history-popover';
  const rect = anchor.getBoundingClientRect();
  popover.style.left = Math.max(8, rect.left - 110) + 'px';
  popover.style.top = (rect.bottom + 5) + 'px';

  for (const item of items) {
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'snippet-history-popover-item' + (item.current ? ' current' : '');
    btn.dataset.branchIndex = String(item.branchIndex);
    btn.disabled = item.current;

    const icon = document.createElement('span');
    icon.className = 'snippet-history-popover-icon';
    icon.textContent = item.current ? '●' : '○';
    btn.appendChild(icon);

    const label = document.createElement('span');
    label.className = 'snippet-history-popover-label';
    label.textContent = item.entry.name || '(untitled)';
    btn.appendChild(label);

    btn.addEventListener('click', async (event) => {
      event.stopPropagation();
      await jumpToSnippetHistoryEntry(item.branchIndex);
    });
    popover.appendChild(btn);
  }

  document.body.appendChild(popover);
  historyPopoverDocClick = (event) => {
    if (!popover.contains(event.target) && event.target !== anchor) {
      closeSnippetHistoryPopover();
    }
  };
  setTimeout(() => document.addEventListener('click', historyPopoverDocClick), 0);
}

function renderList() {
  listEl.innerHTML = '';

  if (shortcuts.length === 0) {
    const empty = document.createElement('p');
    empty.textContent = currentQuery ? 'No matches' : 'No shortcuts yet';
    empty.style.cssText = 'text-align:center;margin-top:32px;color:var(--text-muted);font-size:13px';
    listEl.appendChild(empty);
    return;
  }

  shortcuts.forEach((shortcut, index) => {
    const isSelected = index === selectedIndex;

    const item = document.createElement('div');
    item.className = 'shortcut-list-item';
    item.style.cssText = `
      padding:8px 12px;
      cursor:pointer;
      border-bottom:1px solid var(--border);
      font-size:${fontSize}px;
      transition:background 0.1s;
      border-left:3px solid ${isSelected ? 'var(--accent)' : 'transparent'};
      background:${isSelected ? 'var(--bg-tertiary)' : 'transparent'};
    `;

    if (!isSelected) {
      item.addEventListener('mouseenter', () => { item.style.background = 'var(--bg-secondary)'; });
      item.addEventListener('mouseleave', () => { item.style.background = ''; });
    }

    const nameEl = document.createElement('div');
    nameEl.className = 'shortcut-list-name';
    nameEl.style.cssText = 'font-weight:600;white-space:nowrap;overflow:hidden;text-overflow:ellipsis';
    nameEl.textContent = shortcut.name;
    item.appendChild(nameEl);

    item.addEventListener('click', () => {
      openShortcutById(shortcut.id, { tab: 'code', preserveFilters: true });
    });

    listEl.appendChild(item);
  });
}

function normalizeSnippetSortMode(value) {
  return SNIPPET_SORT_MODES.has(value) ? value : 'name';
}

function normalizeSnippetPanelMode(value) {
  return SNIPPET_PANEL_MODES.has(value) ? value : 'tags';
}

function normalizeSnippetSearchScope(value) {
  return SNIPPET_SEARCH_SCOPES.has(value) ? value : 'name';
}

function tokenizeSnippetQuery(query) {
  return String(query || '').trim().toLowerCase().split(/\s+/).filter(Boolean);
}

function snippetSearchHaystack(shortcut, scope = searchScope) {
  const fields = scope === 'full'
    ? [shortcut?.name, shortcut?.value, shortcut?.description]
    : [shortcut?.name];
  return fields.map(value => String(value || '').toLowerCase()).join('\n');
}

function matchesSnippetSearch(shortcut, query, scope = searchScope) {
  const tokens = tokenizeSnippetQuery(query);
  if (tokens.length === 0) return true;
  const haystack = snippetSearchHaystack(shortcut, scope);
  return tokens.every(token => haystack.includes(token));
}

function parseSnippetTagPatterns(tag) {
  const raw = String(tag?.patterns || '').trim();
  if (!raw) return [];
  try {
    const parsed = JSON.parse(raw);
    if (Array.isArray(parsed)) {
      return parsed.map(value => String(value || '').trim()).filter(Boolean);
    }
  } catch {}
  return raw.split(/[|,]/).map(value => value.trim()).filter(Boolean);
}

function escapeRegexLiteral(value) {
  return String(value).replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function globMatchesName(pattern, name) {
  const regexSource = escapeRegexLiteral(pattern)
    .replace(/\\\*/g, '.*')
    .replace(/\\\?/g, '.');
  try {
    return new RegExp(`^${regexSource}$`, 'i').test(String(name || ''));
  } catch {
    return false;
  }
}

function matchesSelectedSnippetTag(shortcut) {
  if (selectedTagId === null) return true;
  const tag = tags.find(item => Number(item.id) === Number(selectedTagId));
  if (!tag) return true;
  const patterns = parseSnippetTagPatterns(tag);
  if (patterns.length === 0) return true;
  return patterns.some(pattern => globMatchesName(pattern, shortcut?.name));
}

function getShortcutKey(shortcut) {
  if (!shortcut) return null;
  if (shortcut.id !== undefined && shortcut.id !== null) return String(shortcut.id);
  if (shortcut.uuid !== undefined && shortcut.uuid !== null) return String(shortcut.uuid);
  return null;
}

function getSelectedShortcutKey() {
  if (selectedIndex < 0 || selectedIndex >= shortcuts.length) return null;
  return getShortcutKey(shortcuts[selectedIndex]);
}

function compareShortcutNames(a, b) {
  const an = String(a?.name || '').toLowerCase();
  const bn = String(b?.name || '').toLowerCase();
  const byName = an.localeCompare(bn);
  if (byName !== 0) return byName;
  return String(getShortcutKey(a) || '').localeCompare(String(getShortcutKey(b) || ''));
}

function shortcutUpdatedMillis(shortcut) {
  const raw = shortcut?.updated_at || shortcut?.created_at || '';
  const ms = Date.parse(raw);
  return Number.isFinite(ms) ? ms : 0;
}

function sortShortcuts(items) {
  return [...items].sort((a, b) => {
    if (sortMode === 'modified') {
      const byUpdated = shortcutUpdatedMillis(b) - shortcutUpdatedMillis(a);
      if (byUpdated !== 0) return byUpdated;
    }
    return compareShortcutNames(a, b);
  });
}

function applyShortcutSort(preferredShortcutKey = null) {
  shortcuts = sortShortcuts(shortcuts);
  if (preferredShortcutKey !== null) {
    const nextIndex = shortcuts.findIndex(s => getShortcutKey(s) === preferredShortcutKey);
    if (nextIndex >= 0) selectedIndex = nextIndex;
  }
  if (selectedIndex < 0 && shortcuts.length > 0) selectedIndex = 0;
  if (selectedIndex >= shortcuts.length) selectedIndex = shortcuts.length - 1;
}

function snippetSortLabel(mode = sortMode) {
  return mode === 'modified' ? 'Modified' : 'A-Z';
}

function updateSnippetSortButton() {
  if (!sortButtonEl) return;
  sortButtonEl.textContent = `${snippetSortLabel()} ▾`;
  sortButtonEl.title = sortMode === 'modified'
    ? 'Sort snippets by modified date'
    : 'Sort snippets by name';
  sortButtonEl.dataset.sortMode = sortMode;
}

function updateSnippetSearchScopeButton() {
  if (!searchScopeButtonEl) return;
  const isFull = searchScope === 'full';
  searchScopeButtonEl.textContent = isFull ? '▤' : 'T';
  searchScopeButtonEl.title = isFull
    ? 'Search names and snippet content'
    : 'Search snippet names only';
  searchScopeButtonEl.dataset.searchScope = searchScope;
}

async function setSnippetSearchScope(scope) {
  const nextScope = normalizeSnippetSearchScope(scope);
  if (nextScope === searchScope) return;
  searchScope = nextScope;
  updateSnippetSearchScopeButton();
  selectedIndex = -1;
  await loadShortcuts();
  try {
    await call('set_setting', { key: SNIPPETS_SEARCH_SCOPE_SETTING_KEY, value: searchScope });
  } catch (err) {
    showToast('Failed to save snippet search scope: ' + err, 'error');
  }
}

function closeSnippetSortMenu() {
  for (const menu of document.querySelectorAll('.snippet-sort-menu')) {
    menu.remove();
  }
  if (sortMenuDocClick) {
    document.removeEventListener('click', sortMenuDocClick);
    sortMenuDocClick = null;
  }
}

function toggleSnippetSortMenu(anchor) {
  if (document.querySelector('.snippet-sort-menu')) {
    closeSnippetSortMenu();
    return;
  }
  openSnippetSortMenu(anchor);
}

function openSnippetSortMenu(anchor) {
  closeSnippetSortMenu();
  const menu = document.createElement('div');
  menu.className = 'snippet-sort-menu';
  const rect = anchor.getBoundingClientRect();
  menu.style.left = Math.max(8, rect.left) + 'px';
  menu.style.top = (rect.bottom + 4) + 'px';

  const options = [
    { mode: 'name', label: 'A-Z', hint: 'Name' },
    { mode: 'modified', label: 'Modified', hint: 'Newest first' },
  ];
  for (const option of options) {
    const item = document.createElement('button');
    item.type = 'button';
    item.className = 'snippet-sort-menu-item' + (sortMode === option.mode ? ' active' : '');
    item.dataset.sortMode = option.mode;

    const check = document.createElement('span');
    check.className = 'snippet-sort-menu-check';
    check.textContent = sortMode === option.mode ? '✓' : '';
    item.appendChild(check);

    const text = document.createElement('span');
    text.className = 'snippet-sort-menu-label';
    text.textContent = option.label;
    item.appendChild(text);

    const hint = document.createElement('span');
    hint.className = 'snippet-sort-menu-hint';
    hint.textContent = option.hint;
    item.appendChild(hint);

    item.addEventListener('click', async (e) => {
      e.stopPropagation();
      closeSnippetSortMenu();
      await setSnippetSortMode(option.mode);
    });
    menu.appendChild(item);
  }

  document.body.appendChild(menu);
  sortMenuDocClick = (event) => {
    if (!menu.contains(event.target) && event.target !== anchor) {
      closeSnippetSortMenu();
    }
  };
  setTimeout(() => document.addEventListener('click', sortMenuDocClick), 0);
}

async function setSnippetSortMode(mode) {
  const nextMode = normalizeSnippetSortMode(mode);
  if (nextMode === sortMode) return;

  const selectedKey = getSelectedShortcutKey();
  sortMode = nextMode;
  updateSnippetSortButton();
  applyShortcutSort(selectedKey);
  renderList();
  renderDetail();

  try {
    await call('set_setting', { key: SNIPPETS_SORT_SETTING_KEY, value: sortMode });
  } catch (err) {
    showToast('Failed to save snippet sort mode: ' + err, 'error');
  }
}

function createSnippetPanelToggle(panel, icon, title, onClick) {
  const button = document.createElement('button');
  button.type = 'button';
  button.className = `snippet-panel-toggle snippet-${panel}-toggle`;
  button.textContent = icon;
  button.title = title;
  button.addEventListener('click', onClick);
  return button;
}

function updateSnippetPanelToggles() {
  if (tagsToggleButtonEl) {
    tagsToggleButtonEl.dataset.active = showTagsPanel ? '1' : '0';
    tagsToggleButtonEl.title = showTagsPanel ? 'Hide tags panel' : 'Show tags panel';
  }
  if (pinnedToggleButtonEl) {
    pinnedToggleButtonEl.dataset.active = showPinnedPanel ? '1' : '0';
    pinnedToggleButtonEl.title = showPinnedPanel ? 'Hide pinned snippets panel' : 'Show pinned snippets panel';
  }
}

async function setSnippetPanelVisibility(panel, visible) {
  if (panel === 'tags') {
    showTagsPanel = !!visible;
  } else if (panel === 'pinned') {
    showPinnedPanel = !!visible;
  }
  updateSnippetPanelToggles();
  renderSnippetTopPanel();

  try {
    await call('set_setting', { key: SNIPPETS_SHOW_TAGS_SETTING_KEY, value: showTagsPanel ? '1' : '0' });
    await call('set_setting', { key: SNIPPETS_SHOW_PINNED_SETTING_KEY, value: showPinnedPanel ? '1' : '0' });
  } catch (err) {
    showToast('Failed to save snippet panel visibility: ' + err, 'error');
  }
}

function parseLinks(shortcut) {
  try {
    if (Array.isArray(shortcut.links)) return shortcut.links;
    const parsed = JSON.parse(shortcut.links || '[]');
    return Array.isArray(parsed) ? parsed : [];
  } catch { return []; }
}

function hasText(value) {
  return !!(value && String(value).trim());
}

function getSnippetDraftKey(shortcut, baseline = null) {
  const uuid = baseline?.uuid || shortcut?.uuid;
  return uuid
    ? SNIPPET_EDIT_DRAFT_PREFIX + String(uuid)
    : SNIPPET_NEW_DRAFT_KEY;
}

function getLegacySnippetDraftKey(shortcut) {
  return shortcut?.id != null ? SNIPPET_EDIT_DRAFT_PREFIX + String(shortcut.id) : null;
}

function getSnippetRecoveryDraftPrefix(shortcut, baseline = null) {
  const uuid = baseline?.uuid || shortcut?.uuid;
  return uuid ? SNIPPET_RECOVERY_DRAFT_PREFIX + String(uuid) + '_' : '';
}

function isSnippetRecoveryDraftKey(key) {
  return !!key && key.startsWith(SNIPPET_RECOVERY_DRAFT_PREFIX);
}

function normalizeEditorLinks(links) {
  return (Array.isArray(links) ? links : [])
    .map(link => ({
      title: String(link?.title || ''),
      url: String(link?.url || ''),
    }))
    .filter(link => link.title.trim() || link.url.trim());
}

function normalizeEditorSnapshot(snapshot = {}) {
  return {
    name: String(snapshot.name || ''),
    value: String(snapshot.value || ''),
    description: String(snapshot.description || ''),
    links: normalizeEditorLinks(snapshot.links),
  };
}

function emptySnippetSnapshot() {
  return normalizeEditorSnapshot();
}

function snippetSnapshotFromShortcut(shortcut) {
  return normalizeEditorSnapshot({
    name: shortcut?.name || '',
    value: shortcut?.value || '',
    description: shortcut?.description || '',
    links: parseLinks(shortcut || {}),
  });
}

function snippetSnapshotsEqual(a, b) {
  return JSON.stringify(normalizeEditorSnapshot(a)) === JSON.stringify(normalizeEditorSnapshot(b));
}

function snippetSnapshotHasContent(snapshot) {
  const s = normalizeEditorSnapshot(snapshot);
  return !!(
    s.name.trim()
    || s.value
    || s.description.trim()
    || s.links.some(link => link.title.trim() || link.url.trim())
  );
}

function readSnippetDraft(key) {
  try {
    const raw = localStorage.getItem(key);
    if (!raw) return null;
    const parsed = JSON.parse(raw);
    const snapshot = normalizeEditorSnapshot(parsed?.snapshot || parsed);
    if (!snippetSnapshotHasContent(snapshot)) return null;
    return {
      snapshot,
      updatedAt: parsed?.updatedAt || parsed?.timestamp || '',
      baseline: parsed?.baseline || null,
      originalSnapshot: parsed?.originalSnapshot || null,
    };
  } catch {
    return null;
  }
}

function writeSnippetDraft(key, snapshot, initialSnapshot, baseline = null) {
  const normalized = normalizeEditorSnapshot(snapshot);
  try {
    if (!snippetSnapshotHasContent(normalized) || snippetSnapshotsEqual(normalized, initialSnapshot)) {
      localStorage.removeItem(key);
      return;
    }
    localStorage.setItem(key, JSON.stringify({
      updatedAt: new Date().toISOString(),
      ...draftEnvelope(normalized, baseline),
    }));
  } catch {
    // Best-effort local protection only. Save must not be blocked by storage.
  }
}

function clearSnippetDraft(key) {
  if (!key) return;
  try { localStorage.removeItem(key); } catch {}
}

function findSnippetDraft(shortcut, baseline) {
  const workingKey = getSnippetDraftKey(shortcut, baseline);
  const workingDraft = readSnippetDraft(workingKey);
  if (workingDraft) return { key: workingKey, draft: workingDraft };
  const legacyKey = getLegacySnippetDraftKey(shortcut);
  const legacyDraft = legacyKey && legacyKey !== workingKey ? readSnippetDraft(legacyKey) : null;
  if (legacyDraft) return { key: legacyKey, draft: legacyDraft };
  const recoveryPrefix = getSnippetRecoveryDraftPrefix(shortcut, baseline);
  if (!recoveryPrefix) return null;
  try {
    const keys = Object.keys(localStorage)
      .filter(key => key.startsWith(recoveryPrefix))
      .sort()
      .reverse();
    for (const key of keys) {
      const draft = readSnippetDraft(key);
      if (draft) return { key, draft };
    }
  } catch {}
  return null;
}

function archiveUnsafeSnippetDraft(sourceKey, shortcut, baseline) {
  if (!sourceKey) return null;
  if (isSnippetRecoveryDraftKey(sourceKey)) return sourceKey;
  const prefix = getSnippetRecoveryDraftPrefix(shortcut, baseline);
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

function formatSnippetDraftTime(updatedAt) {
  if (!updatedAt) return 'recently';
  const date = new Date(updatedAt);
  if (!Number.isFinite(date.getTime())) return 'recently';
  return date.toLocaleString([], {
    year: 'numeric',
    month: 'short',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
  });
}

async function chooseSnippetDraft(draft, title) {
  const body = document.createElement('div');
  body.style.cssText = 'display:flex;flex-direction:column;gap:8px;font-size:13px;line-height:1.45;color:var(--text)';

  const intro = document.createElement('p');
  intro.style.margin = '0';
  intro.textContent = `Found an unsaved local draft from ${formatSnippetDraftTime(draft.updatedAt)}.`;
  body.appendChild(intro);

  const hint = document.createElement('p');
  hint.style.cssText = 'margin:0;color:var(--text-muted)';
  hint.textContent = 'Drafts stay on this desktop and are cleared after a successful save or explicit discard.';
  body.appendChild(hint);

  try {
    return await showModal({
      title,
      body,
      cancelText: 'Start empty',
      confirmText: title === 'Unsaved snippet draft' ? 'Restore new copy' : 'Restore',
      onConfirm: () => 'restore',
      extraActions: [{
        text: 'Discard draft',
        className: 'btn-danger',
        onClick: () => 'discard',
      }],
    });
  } catch {
    return 'empty';
  }
}

async function chooseUnsafeSnippetDraft(draft, currentSnapshot) {
  const body = document.createElement('div');
  body.style.cssText = 'display:flex;flex-direction:column;gap:8px;font-size:13px;line-height:1.45;color:var(--text)';

  const explanation = document.createElement('p');
  explanation.style.margin = '0';
  explanation.textContent = 'This draft belongs to a different or unverifiable profile/record. It cannot be attached to the current item.';
  body.appendChild(explanation);

  for (const [label, snapshot] of [['Current saved item', currentSnapshot], ['Local draft', draft.snapshot]]) {
    const heading = document.createElement('strong');
    heading.textContent = label;
    body.appendChild(heading);
    const comparison = document.createElement('pre');
    comparison.style.cssText = 'margin:0;max-height:120px;overflow:auto;white-space:pre-wrap;word-break:break-word;background:var(--bg-secondary);padding:8px;border-radius:5px';
    comparison.textContent = [snapshot.name || '(untitled)', snapshot.value || '', snapshot.description || '']
      .filter(Boolean)
      .join('\n');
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

async function confirmDiscardSnippetChanges() {
  const body = document.createElement('div');
  body.style.cssText = 'display:flex;flex-direction:column;gap:8px;font-size:13px;line-height:1.45;color:var(--text)';

  const text = document.createElement('p');
  text.style.margin = '0';
  text.textContent = 'This snippet has unsaved changes. Discard them and close the editor?';
  body.appendChild(text);

  const hint = document.createElement('p');
  hint.style.cssText = 'margin:0;color:var(--text-muted)';
  hint.textContent = 'Choose Continue editing to keep the editor open.';
  body.appendChild(hint);

  try {
    await showModal({
      title: 'Discard unsaved changes?',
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

async function openNewSnippetEditor() {
  const draft = readSnippetDraft(SNIPPET_NEW_DRAFT_KEY);
  if (!draft) {
    openEditor(null);
    return;
  }

  const choice = await chooseSnippetDraft(draft, 'Unsaved snippet draft');
  if (choice === 'discard') clearSnippetDraft(SNIPPET_NEW_DRAFT_KEY);
  openEditor(null, choice === 'restore' ? { draftSnapshot: draft.snapshot } : {});
}

async function openExistingSnippetEditor(shortcut) {
  let nativeSnapshot;
  try {
    nativeSnapshot = await readContentSnapshot('snippet', shortcut);
  } catch (err) {
    showToast('Failed to open snippet: ' + errorMessage(err), 'error');
    return;
  }
  const canonical = nativeSnapshot.model;
  const baseline = baselineFromSnapshot(nativeSnapshot);
  const savedSnapshot = snippetSnapshotFromShortcut(canonical);
  const draftEntry = findSnippetDraft(canonical, baseline);
  const sourceDraftKey = draftEntry?.key || null;
  const draft = draftEntry?.draft || null;
  if (!draft || snippetSnapshotsEqual(draft.snapshot, savedSnapshot)) {
    openEditor(canonical, { baseline });
    return;
  }

  let restoredBaseline = null;
  if (!isSnippetRecoveryDraftKey(sourceDraftKey) && draftMatchesIdentity(draft, baseline)) {
    try { restoredBaseline = baselineFromDraft(draft, 'snippet'); } catch {}
  }
  if (!restoredBaseline) {
    const unsafeChoice = await chooseUnsafeSnippetDraft(draft, savedSnapshot);
    if (unsafeChoice === 'discard') {
      clearSnippetDraft(sourceDraftKey);
      openEditor(canonical, { baseline });
      return;
    }
    if (unsafeChoice === 'recover') {
      openEditor(null, { draftSnapshot: draft.snapshot, sourceDraftKey });
    } else {
      if (!archiveUnsafeSnippetDraft(sourceDraftKey, canonical, baseline)) {
        showToast('Could not protect the local draft. The current snippet was not opened.', 'error');
        return;
      }
      openEditor(canonical, { baseline });
    }
    return;
  }

  const choice = await chooseSnippetDraft(draft, 'Unsaved edit draft');
  if (choice === 'discard') clearSnippetDraft(sourceDraftKey);
  if (choice === 'restore') {
    openEditor(restoredBaseline.snapshot.model, {
      draftSnapshot: draft.snapshot,
      baseline: restoredBaseline,
      sourceDraftKey,
    });
    return;
  }
  openEditor(canonical, { baseline });
}

function isMarkdownLike(text) {
  return /(?:^#{1,6}\s|\*\*|__|\[.+\]\(.+\)|```|^\s*[-*]\s|\|.+\|)/m.test(text || '');
}

function normalizeMarkdownFences(text) {
  if (typeof text !== 'string' || !text) return text;
  return text.replace(/^[ \t]+(```[^\n\r]*)$/gm, '$1');
}

function renderMarkdownHtml(text) {
  return marked(normalizeMarkdownFences(text || ''));
}

const SNIPPET_KEY_COLORS = [
  '#58a6ff', '#3fb950', '#d29922', '#a371f7', '#f778ba',
  '#ff7b72', '#39c5cf', '#bc8cff', '#f0883e', '#8b949e',
  '#2dd4bf', '#facc15', '#fb7185', '#60a5fa', '#c084fc',
  '#34d399', '#f97316', '#e879f9', '#22d3ee', '#a3e635',
  '#f472b6', '#818cf8', '#f59e0b', '#14b8a6', '#c4b5fd',
  '#ef4444', '#84cc16', '#06b6d4', '#eab308', '#94a3b8',
];

function extractSnippetKeys(name) {
  const seen = new Set();
  const keys = [];
  String(name || '')
    .split('_')
    .map(part => part.trim().toLowerCase())
    .filter(part => part && !/\s/.test(part))
    .forEach(part => {
      if (!seen.has(part)) {
        seen.add(part);
        keys.push(part);
      }
    });
  return keys;
}

function getSnippetKeys(shortcut) {
  return extractSnippetKeys(shortcut?.name || '');
}

function getKeyColor(key) {
  let hash = 0;
  for (let i = 0; i < key.length; i++) {
    hash = ((hash << 5) - hash) + key.charCodeAt(i);
    hash |= 0;
  }
  return SNIPPET_KEY_COLORS[Math.abs(hash) % SNIPPET_KEY_COLORS.length];
}

function getKeyCloudItems() {
  const counts = new Map();
  for (const shortcut of allShortcuts) {
    for (const key of getSnippetKeys(shortcut)) {
      counts.set(key, (counts.get(key) || 0) + 1);
    }
  }
  const maxCount = Math.max(1, ...counts.values());
  return [...counts.entries()]
    .map(([key, count]) => ({
      key,
      count,
      color: getKeyColor(key),
      size: getKeyBubbleDiameter(count, maxCount),
    }))
    .sort((a, b) => b.count - a.count || a.key.localeCompare(b.key));
}

function getKeyCloudFingerprint() {
  return allShortcuts
    .map(shortcut => `${shortcut.id}:${shortcut.updated_at || ''}:${shortcut.name || ''}`)
    .sort()
    .join('|');
}

function readKeyCloudAlgorithm() {
  try {
    const stored = localStorage.getItem(KEY_CLOUD_ALGORITHM_KEY);
    return KEY_CLOUD_ALGORITHMS.has(stored) ? stored : 'dense';
  } catch {
    return 'dense';
  }
}

function writeKeyCloudAlgorithm(algorithm) {
  keyCloudAlgorithm = KEY_CLOUD_ALGORITHMS.has(algorithm) ? algorithm : 'dense';
  try {
    localStorage.setItem(KEY_CLOUD_ALGORITHM_KEY, keyCloudAlgorithm);
  } catch {
    // Algorithm selection is a UI preference; ignore storage failures.
  }
}

function getKeyCloudAlgorithmLabel(algorithm = keyCloudAlgorithm) {
  return algorithm === 'fast' ? 'Fast' : 'Dense';
}

function readStoredKeyCloudCache({ allowStale = false, algorithm = keyCloudAlgorithm } = {}) {
  try {
    const raw = localStorage.getItem(KEY_CLOUD_CACHE_KEY);
    if (!raw) return null;
    const cache = JSON.parse(raw);
    if (cache.schema !== KEY_CLOUD_CACHE_SCHEMA) return null;
    if (!Array.isArray(cache.items) || !Array.isArray(cache.nodes)) return null;
    if (cache.algorithm !== algorithm) return null;
    if (!allowStale && cache.fingerprint !== getKeyCloudFingerprint()) return null;
    return cache;
  } catch {
    return null;
  }
}

function writeStoredKeyCloudCache(cache) {
  keyCloudCache = cache;
  try {
    localStorage.setItem(KEY_CLOUD_CACHE_KEY, JSON.stringify(cache));
  } catch {
    // Cache is an optimization; ignore quota/private-mode failures.
  }
}

function notifyKeyCloudProgress(update) {
  keyCloudProgress = { ...keyCloudProgress, ...update };
  keyCloudProgressListeners.forEach(listener => listener(keyCloudProgress));
}

function subscribeKeyCloudProgress(listener) {
  keyCloudProgressListeners.add(listener);
  listener(keyCloudProgress);
  return () => keyCloudProgressListeners.delete(listener);
}

function refreshKeyCloudCacheInBackground() {
  getKeyCloudLayoutCache().catch(() => {});
}

function getKeyCloudLayoutCache({ force = false, algorithm = keyCloudAlgorithm } = {}) {
  const fingerprint = getKeyCloudFingerprint();
  const buildKey = `${algorithm}:${fingerprint}`;
  const validCache = !force && (keyCloudCache?.fingerprint === fingerprint && keyCloudCache?.algorithm === algorithm
    ? keyCloudCache
    : readStoredKeyCloudCache({ algorithm }));
  if (validCache) {
    keyCloudCache = validCache;
    notifyKeyCloudProgress({ status: 'ready', percent: 100, message: 'Ready' });
    return Promise.resolve(validCache);
  }

  if (keyCloudBuildPromise && keyCloudBuildFingerprint === buildKey) {
    return keyCloudBuildPromise;
  }

  const buildSeq = ++keyCloudBuildSeq;
  keyCloudBuildFingerprint = buildKey;
  const items = getKeyCloudItems();
  notifyKeyCloudProgress({
    status: 'building',
    percent: items.length === 0 ? 100 : 1,
    message: items.length === 0 ? 'No keys' : `Preparing ${getKeyCloudAlgorithmLabel(algorithm).toLowerCase()} key cloud...`,
  });

  keyCloudBuildPromise = (async () => {
    const nodes = await getPackedKeyCloudNodes(items, progress => {
      if (buildSeq !== keyCloudBuildSeq) return;
      notifyKeyCloudProgress(progress);
    }, { algorithm });
    const cache = {
      schema: KEY_CLOUD_CACHE_SCHEMA,
      fingerprint,
      algorithm,
      items,
      nodes,
      builtAt: Date.now(),
    };
    if (buildSeq === keyCloudBuildSeq) {
      writeStoredKeyCloudCache(cache);
      notifyKeyCloudProgress({ status: 'ready', percent: 100, message: 'Ready' });
    }
    return cache;
  })().finally(() => {
    if (buildSeq === keyCloudBuildSeq) {
      keyCloudBuildPromise = null;
      keyCloudBuildFingerprint = '';
    }
  });

  return keyCloudBuildPromise;
}

function getKeyBubbleDiameter(count, maxCount) {
  return Math.max(52, Math.round(48 + (count / Math.max(1, maxCount)) * 108));
}

function getKeyBubbleFontSize(size, key) {
  const base = size < 62 ? size / 7.8 : size / 6.9;
  const longKeyPenalty = key.length > 7 ? Math.min(3, (key.length - 7) * 0.45) : 0;
  return Math.max(8, Math.min(18, Math.round(base - longKeyPenalty)));
}

async function getPackedKeyCloudNodes(items, onProgress = () => {}, { algorithm = 'dense' } = {}) {
  if (algorithm === 'fast') {
    return getFastKeyCloudNodes(items, onProgress);
  }
  return getDenseKeyCloudNodes(items, onProgress);
}

async function getDenseKeyCloudNodes(items, onProgress = () => {}) {
  const placed = [];
  const gap = 0;
  let lastYield = performance.now();

  function collides(candidate) {
    return placed.some(item => {
      const dist = Math.hypot(candidate.x - item.x, candidate.y - item.y);
      return dist < (candidate.size + item.size) / 2 + gap - 0.25;
    });
  }

  for (let index = 0; index < items.length; index++) {
    const item = items[index];
    if (index === 0) {
      placed.push({ ...item, x: 0, y: 0 });
      continue;
    }

    let best = null;
    for (const anchor of placed) {
      const radius = (item.size + anchor.size) / 2 + gap;
      const steps = Math.max(96, Math.ceil((Math.PI * 2 * radius) / 4));
      for (let step = 0; step < steps; step++) {
        const angle = (step / steps) * Math.PI * 2 + index * 0.381966;
        const candidate = {
          ...item,
          x: anchor.x + Math.cos(angle) * radius,
          y: anchor.y + Math.sin(angle) * radius,
        };
        if (collides(candidate)) continue;

        const centerScore = Math.hypot(candidate.x, candidate.y);
        const verticalPenalty = Math.abs(candidate.y) * 0.018;
        const anchorPenalty = Math.hypot(anchor.x, anchor.y) * 0.01;
        const score = centerScore + verticalPenalty + anchorPenalty;
        if (!best || score < best.score) best = { ...candidate, score };
      }

      if (performance.now() - lastYield > 16) {
        onProgress({
          status: 'building',
          percent: Math.max(1, Math.round((index / Math.max(1, items.length)) * 100)),
          message: `Building dense key cloud ${index}/${items.length}`,
        });
        await new Promise(resolve => setTimeout(resolve, 0));
        lastYield = performance.now();
      }
    }

    if (!best) {
      best = findRingKeyCloudNode(item, placed, gap, index);
    }

    const node = best || { ...item, x: index * item.size, y: 0 };
    placed.push(node);
    onProgress({
      status: 'building',
      percent: Math.max(1, Math.round(((index + 1) / Math.max(1, items.length)) * 100)),
      message: `Building dense key cloud ${index + 1}/${items.length}`,
    });
  }

  return placed.map(({ score, ...item }) => item);
}

function findRingKeyCloudNode(item, placed, gap, index) {
  let best = null;
  for (let radius = item.size / 2; radius < 6500 && !best; radius += 2) {
    const steps = Math.max(72, Math.ceil((Math.PI * 2 * radius) / 6));
    for (let step = 0; step < steps; step++) {
      const angle = (step / steps) * Math.PI * 2 + index * 0.618;
      const candidate = {
        ...item,
        x: Math.cos(angle) * radius,
        y: Math.sin(angle) * radius,
      };
      const collision = placed.some(other => {
        const dist = Math.hypot(candidate.x - other.x, candidate.y - other.y);
        return dist < (candidate.size + other.size) / 2 + gap - 0.25;
      });
      if (collision) continue;

      const score = Math.hypot(candidate.x, candidate.y) + Math.abs(candidate.y) * 0.018;
      if (!best || score < best.score) best = { ...candidate, score };
    }
  }
  return best;
}

async function getFastKeyCloudNodes(items, onProgress = () => {}) {
  const placed = [];
  const gap = 3;
  const maxSize = Math.max(1, ...items.map(item => item.size));
  const cellSize = maxSize + gap;
  const grid = new Map();
  let lastYield = performance.now();

  function addToGrid(item) {
    const key = keyCloudCellKey(item.x, item.y, cellSize);
    const bucket = grid.get(key) || [];
    bucket.push(item);
    grid.set(key, bucket);
  }

  function collides(candidate) {
    const cellX = Math.floor(candidate.x / cellSize);
    const cellY = Math.floor(candidate.y / cellSize);
    for (let dx = -1; dx <= 1; dx++) {
      for (let dy = -1; dy <= 1; dy++) {
        const bucket = grid.get(`${cellX + dx}:${cellY + dy}`);
        if (!bucket) continue;
        for (const item of bucket) {
          const dist = Math.hypot(candidate.x - item.x, candidate.y - item.y);
          if (dist < (candidate.size + item.size) / 2 + gap) return true;
        }
      }
    }
    return false;
  }

  for (let index = 0; index < items.length; index++) {
    const item = items[index];
    if (index === 0) {
      const first = { ...item, x: 0, y: 0 };
      placed.push(first);
      addToGrid(first);
      continue;
    }

    let best = null;
    for (let radius = item.size / 2; radius < 5000 && !best; radius += 7) {
      const steps = Math.max(20, Math.ceil((Math.PI * 2 * radius) / 18));
      for (let step = 0; step < steps; step++) {
        const angle = (step / steps) * Math.PI * 2 + index * 0.618;
        const candidate = {
          ...item,
          x: Math.cos(angle) * radius,
          y: Math.sin(angle) * radius,
        };
        if (collides(candidate)) continue;

        const score = Math.hypot(candidate.x, candidate.y) + Math.abs(candidate.y) * 0.04;
        if (!best || score < best.score) best = { ...candidate, score };
      }

      if (performance.now() - lastYield > 16) {
        onProgress({
          status: 'building',
          percent: Math.max(1, Math.round((index / Math.max(1, items.length)) * 100)),
          message: `Building key cloud ${index}/${items.length}`,
        });
        await new Promise(resolve => setTimeout(resolve, 0));
        lastYield = performance.now();
      }
    }

    const node = best || { ...item, x: index * (item.size + gap), y: 0 };
    placed.push(node);
    addToGrid(node);
    onProgress({
      status: 'building',
      percent: Math.max(1, Math.round(((index + 1) / Math.max(1, items.length)) * 100)),
      message: `Building key cloud ${index + 1}/${items.length}`,
    });
  }

  return placed.map(({ score, ...item }) => item);
}

function keyCloudCellKey(x, y, cellSize) {
  return `${Math.floor(x / cellSize)}:${Math.floor(y / cellSize)}`;
}

function getRelatedSnippets(shortcut) {
  const sourceKeys = getSnippetKeys(shortcut);
  if (sourceKeys.length === 0) return [];
  const sourceSet = new Set(sourceKeys);

  return allShortcuts
    .filter(other => other.id !== shortcut.id)
    .map(other => {
      const otherKeys = getSnippetKeys(other);
      const sharedKeys = sourceKeys.filter(key => sourceSet.has(key) && otherKeys.includes(key));
      return { shortcut: other, sharedKeys };
    })
    .filter(item => item.sharedKeys.length > 0)
    .sort((a, b) => (
      b.sharedKeys.length - a.sharedKeys.length ||
      a.shortcut.name.localeCompare(b.shortcut.name)
    ));
}

function getDetailTabs(shortcut, links, related) {
  const tabs = [{ id: 'code', label: 'Code' }];
  if (hasText(shortcut.description)) tabs.push({ id: 'description', label: 'Description' });
  if (links.length > 0) tabs.push({ id: 'links', label: 'Links' });
  if (hasText(shortcut.obsidian_note)) tabs.push({ id: 'note', label: 'Note' });
  if (related.length > 0) tabs.push({ id: 'related', label: 'Related' });
  return tabs;
}

function ensureValidDetailTab(tabs) {
  if (!tabs.some(tab => tab.id === detailTab)) detailTab = 'code';
}

function renderDetail() {
  detailEl.innerHTML = '';

  if (selectedIndex < 0 || selectedIndex >= shortcuts.length) {
    const hint = document.createElement('p');
    hint.textContent = 'Select a snippet from the list';
    hint.style.cssText = 'color:var(--text-muted);text-align:center;margin-top:32px';
    detailEl.appendChild(hint);
    return;
  }

  const shortcut = shortcuts[selectedIndex];
  const links = parseLinks(shortcut);
  const hasLinks = links.length > 0;
  const hasNote = shortcut.obsidian_note && shortcut.obsidian_note.trim();
  const related = getRelatedSnippets(shortcut);
  const tabs = getDetailTabs(shortcut, links, related);
  ensureValidDetailTab(tabs);

  // Header: name + actions — dark bg zone
  const header = document.createElement('div');
  header.style.cssText = 'display:flex;align-items:center;padding:10px 18px;border-bottom:1px solid var(--border);flex-shrink:0;gap:10px;background:var(--bg-secondary)';

  const historyControls = document.createElement('div');
  historyControls.className = 'snippet-history-controls';

  const backBtn = document.createElement('button');
  backBtn.type = 'button';
  backBtn.className = 'snippet-history-back';
  backBtn.textContent = '‹';
  backBtn.title = 'Back to previous snippet';
  backBtn.disabled = snippetHistoryBack.length === 0;
  backBtn.addEventListener('click', () => navigateSnippetHistoryBack());
  historyControls.appendChild(backBtn);

  const historyBtn = document.createElement('button');
  historyBtn.type = 'button';
  historyBtn.className = 'snippet-history-button';
  historyBtn.textContent = '◷';
  historyBtn.title = 'Snippet history';
  historyBtn.addEventListener('click', (event) => {
    event.stopPropagation();
    toggleSnippetHistoryPopover(historyBtn);
  });
  historyControls.appendChild(historyBtn);

  const forwardBtn = document.createElement('button');
  forwardBtn.type = 'button';
  forwardBtn.className = 'snippet-history-forward';
  forwardBtn.textContent = '›';
  forwardBtn.title = 'Forward to next snippet';
  forwardBtn.disabled = snippetHistoryForward.length === 0;
  forwardBtn.addEventListener('click', () => navigateSnippetHistoryForward());
  historyControls.appendChild(forwardBtn);

  header.appendChild(historyControls);

  const nameEl = document.createElement('h3');
  nameEl.style.cssText = `margin:0;font-size:${fontSize + 1}px;font-weight:700;color:#f0f6fc;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;min-width:0;font-family:'SF Mono','Cascadia Code','Fira Code',monospace;letter-spacing:-0.3px`;
  nameEl.textContent = shortcut.name;
  header.appendChild(nameEl);

  // Action buttons
  const actions = document.createElement('div');
  actions.className = 'snippet-detail-actions';
  actions.style.cssText = 'display:flex;gap:6px;flex-shrink:0;margin-left:auto';

  const pinBtn = document.createElement('button');
  pinBtn.type = 'button';
  pinBtn.className = 'snippet-pin-button snippet-icon-action';
  pinBtn.textContent = '📌';
  pinBtn.title = shortcut.is_pinned ? 'Unpin snippet' : 'Pin snippet';
  pinBtn.dataset.pinned = shortcut.is_pinned ? '1' : '0';
  pinBtn.dataset.active = shortcut.is_pinned ? '1' : '0';
  pinBtn.addEventListener('click', () => toggleShortcutPinned(shortcut));

  const shareBtn = document.createElement('button');
  shareBtn.type = 'button';
  shareBtn.className = 'snippet-icon-action';
  shareBtn.textContent = '🔗';
  shareBtn.title = 'Share public link';
  shareBtn.addEventListener('click', () => openShareLinkModal({
    itemType: 'shortcut',
    itemUuid: shortcut.uuid,
    title: shortcut.name || 'Shared snippet',
  }));

  const copyBtn = document.createElement('button');
  copyBtn.textContent = 'Copy';
  copyBtn.style.cssText = 'padding:4px 10px;font-size:11px;font-weight:500;background:var(--accent);color:white;border:none;border-radius:4px;cursor:pointer';
  copyBtn.addEventListener('click', () => copyToClipboard(shortcut.value));

  const editBtn = document.createElement('button');
  editBtn.textContent = 'Edit';
  editBtn.style.cssText = 'padding:4px 10px;font-size:11px;font-weight:500;background:transparent;color:var(--text-muted);border:1px solid var(--border);border-radius:4px;cursor:pointer';
  editBtn.addEventListener('click', () => openExistingSnippetEditor(shortcut));

  const delBtn = document.createElement('button');
  delBtn.textContent = 'Del';
  delBtn.style.cssText = 'padding:4px 10px;font-size:11px;font-weight:500;background:transparent;color:var(--danger);border:1px solid var(--border);border-radius:4px;cursor:pointer';
  delBtn.addEventListener('click', () => confirmDelete(shortcut));

  actions.appendChild(pinBtn);
  actions.appendChild(shareBtn);
  actions.appendChild(copyBtn);
  actions.appendChild(editBtn);
  actions.appendChild(delBtn);
  header.appendChild(actions);
  detailEl.appendChild(header);

  if (tabs.length > 1) {
    const tabBar = document.createElement('div');
    tabBar.className = 'snippet-detail-tabs';
    tabs.forEach(tab => {
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'snippet-detail-tab' + (detailTab === tab.id ? ' active' : '');
      btn.textContent = tab.label;
      btn.addEventListener('click', () => {
        detailTab = tab.id;
        renderDetail();
      });
      tabBar.appendChild(btn);
    });
    detailEl.appendChild(tabBar);
  }

  if (detailTab === 'code') {
    renderCodeTab(shortcut, links, hasLinks);
  } else if (detailTab === 'description') {
    renderDescriptionTab(shortcut);
  } else if (detailTab === 'links') {
    renderLinksTab(links);
  } else if (detailTab === 'note' && hasNote) {
    renderNoteView(shortcut);
  } else if (detailTab === 'related') {
    renderRelatedTab(related);
  } else {
    detailTab = 'code';
    renderCodeTab(shortcut, links, hasLinks);
  }
  recordCurrentSnippetView(shortcut);
}

function recordCurrentSnippetView(shortcut) {
  if (!shortcut || window.__keyboardHelperActiveTab !== 'shortcuts') return;
  window.dispatchEvent(new CustomEvent('view-history:record', {
    detail: {
      key: `shortcut:${shortcut.uuid || shortcut.id}`,
      moduleId: 'shortcuts',
      objectType: 'shortcut',
      objectId: shortcut.id,
      objectUuid: shortcut.uuid || null,
      title: shortcut.name || '(untitled)',
      label: 'Shortcuts',
      icon: '🏷️',
      detail: { detailTab: detailTab || 'code' },
    },
  }));
}

function renderCodeTab(shortcut) {
  const mainView = document.createElement('div');
  mainView.style.cssText = 'flex:1;display:flex;flex-direction:column;overflow-y:auto';

  // Snippet value — render as markdown if content has markdown markers, otherwise raw
  const hasMarkdown = isMarkdownLike(shortcut.value);

  let valueEl;
  if (hasMarkdown) {
    valueEl = document.createElement('div');
    valueEl.className = 'markdown-body snippet-tab-content';
    valueEl.style.cssText = `font-size:${fontSize}px;padding:16px 18px;line-height:1.6`;
    valueEl.innerHTML = renderMarkdownHtml(shortcut.value);
    enhanceMarkdownCodeBlocks(valueEl);
    enhanceMarkdownFigures(valueEl);
  } else {
    valueEl = document.createElement('pre');
    valueEl.className = 'snippet-tab-content';
    valueEl.style.cssText = `font-family:'SF Mono','Cascadia Code','Fira Code',monospace;font-size:${fontSize - 1}px;line-height:1.65;color:var(--text);padding:16px 18px;white-space:pre-wrap;word-break:break-word;margin:0`;
    valueEl.textContent = shortcut.value;
  }
  mainView.appendChild(valueEl);

  detailEl.appendChild(mainView);
}

function renderDescriptionTab(shortcut) {
  const view = document.createElement('div');
  view.className = 'snippet-tab-pane snippet-tab-content';
  view.style.cssText = `flex:1;overflow-y:auto;padding:16px 18px;font-size:${fontSize - 1}px;color:var(--text);line-height:1.5`;

  if (isMarkdownLike(shortcut.description)) {
    view.classList.add('markdown-body');
    view.innerHTML = renderMarkdownHtml(shortcut.description);
    enhanceMarkdownCodeBlocks(view);
    enhanceMarkdownFigures(view);
  } else {
    view.style.whiteSpace = 'pre-wrap';
    view.style.wordBreak = 'break-word';
    view.textContent = shortcut.description;
  }

  detailEl.appendChild(view);
}

function renderLinksTab(links) {
  const view = document.createElement('div');
  view.className = 'snippet-tab-pane snippet-links-tab';
  view.style.cssText = 'flex:1;overflow-y:auto;padding:14px 18px;display:flex;flex-direction:column;gap:8px';

  links.forEach(link => {
    const row = document.createElement('div');
    row.className = 'snippet-link-row';

    const meta = document.createElement('div');
    meta.className = 'snippet-link-meta';

    const title = document.createElement('div');
    title.className = 'snippet-link-title';
    title.textContent = link.title || link.url;
    meta.appendChild(title);

    const url = document.createElement('div');
    url.className = 'snippet-link-url';
    url.textContent = link.url;
    meta.appendChild(url);
    row.appendChild(meta);

    const browserBtn = document.createElement('button');
    browserBtn.type = 'button';
    browserBtn.className = 'snippet-link-action';
    browserBtn.textContent = '↗';
    browserBtn.title = 'Open in browser';
    browserBtn.addEventListener('click', async () => {
      try { await call('open_url', { url: link.url }); } catch (err) { showToast('Error: ' + err, 'error'); }
    });
    row.appendChild(browserBtn);

    const windowBtn = document.createElement('button');
    windowBtn.type = 'button';
    windowBtn.className = 'snippet-link-action';
    windowBtn.textContent = '▣';
    windowBtn.title = 'Open in app window';
    windowBtn.addEventListener('click', async () => {
      try { await call('open_link_window', { url: link.url, title: link.title || link.url }); } catch (err) { showToast('Error: ' + err, 'error'); }
    });
    row.appendChild(windowBtn);

    view.appendChild(row);
  });

  detailEl.appendChild(view);
}

function renderRelatedTab(related) {
  const view = document.createElement('div');
  view.className = 'snippet-tab-pane snippet-related-tab';

  related.forEach(item => {
    const row = document.createElement('button');
    row.type = 'button';
    row.className = 'snippet-related-row';

    const name = document.createElement('span');
    name.className = 'snippet-related-name';
    name.textContent = item.shortcut.name;
    row.appendChild(name);

    const keys = document.createElement('span');
    keys.className = 'snippet-related-keys';
    item.sharedKeys.forEach(key => {
      keys.appendChild(createKeyPill(key));
    });
    row.appendChild(keys);

    row.addEventListener('click', () => {
      openShortcutById(item.shortcut.id, { tab: 'code', preserveFilters: true });
    });

    view.appendChild(row);
  });

  detailEl.appendChild(view);
}

function createKeyPill(key) {
  const pill = document.createElement('span');
  pill.className = 'snippet-key-pill';
  pill.textContent = key;
  const color = getKeyColor(key);
  pill.style.borderColor = color;
  pill.style.color = color;
  pill.style.background = color + '18';
  return pill;
}

// ── Obsidian Note View ──────────────────────────────────────


async function renderNoteView(shortcut) {
  const noteView = document.createElement('div');
  noteView.style.cssText = 'flex:1;display:flex;flex-direction:column;overflow:hidden';

  const hasNote = shortcut.obsidian_note && shortcut.obsidian_note.trim();

  if (hasNote) {
    // Show note path
    const pathBar = document.createElement('div');
    pathBar.style.cssText = 'padding:8px 16px;border-bottom:1px solid var(--border);font-size:12px;color:var(--text-muted);display:flex;align-items:center;gap:8px;flex-shrink:0';
    const pathLabel = document.createElement('span');
    pathLabel.textContent = shortcut.obsidian_note;
    pathLabel.style.cssText = 'flex:1;overflow:hidden;text-overflow:ellipsis;white-space:nowrap';
    pathBar.appendChild(pathLabel);

    const unlinkBtn = document.createElement('button');
    unlinkBtn.textContent = 'Unlink';
    unlinkBtn.className = 'btn-secondary';
    unlinkBtn.style.cssText = 'padding:2px 10px;font-size:11px;flex-shrink:0';
    unlinkBtn.addEventListener('click', async () => {
      try {
        const snapshot = await readContentSnapshot('snippet', shortcut);
        await call('link_obsidian_note', {
          snippetId: shortcut.id,
          notePath: '',
          expectedRevision: expectedRevision(baselineFromSnapshot(snapshot)),
        });
        showToast('Note unlinked', 'success');
        await loadShortcuts();
      } catch (err) { showToast('Error: ' + errorMessage(err), 'error'); }
    });
    pathBar.appendChild(unlinkBtn);
    noteView.appendChild(pathBar);

    // Read and render note content
    const contentArea = document.createElement('div');
    contentArea.style.cssText = 'flex:1;overflow-y:auto;padding:16px 20px;font-size:14px;color:var(--text);line-height:1.6';

    try {
      const md = await call('read_obsidian_note', { notePath: shortcut.obsidian_note });
      contentArea.classList.add('markdown-body');
      contentArea.innerHTML = renderMarkdownHtml(md);
      enhanceMarkdownCodeBlocks(contentArea);
      enhanceMarkdownFigures(contentArea);
    } catch (err) {
      contentArea.innerHTML = `<div style="color:var(--text-muted);text-align:center;margin-top:32px">
        <p>Cannot read note: ${err}</p>
        <p style="font-size:12px">The file may have been moved or deleted.</p>
      </div>`;
    }
    noteView.appendChild(contentArea);
  } else {
    // No linked note - show actions
    const emptyView = document.createElement('div');
    emptyView.style.cssText = 'flex:1;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:16px;color:var(--text-muted)';

    const msg = document.createElement('p');
    msg.textContent = 'No linked Obsidian note';
    msg.style.cssText = 'font-size:14px;margin:0';
    emptyView.appendChild(msg);

    if (obsidianConfigured) {
      const actions = document.createElement('div');
      actions.style.cssText = 'display:flex;gap:10px';

      const createBtn = document.createElement('button');
      createBtn.textContent = 'Create note';
      createBtn.style.cssText = 'padding:6px 16px;font-size:13px';
      createBtn.addEventListener('click', () => openCreateNoteModal(shortcut));
      actions.appendChild(createBtn);

      const linkBtn = document.createElement('button');
      linkBtn.textContent = 'Link existing note';
      linkBtn.className = 'btn-secondary';
      linkBtn.style.cssText = 'padding:6px 16px;font-size:13px';
      linkBtn.addEventListener('click', () => openLinkNoteModal(shortcut));
      actions.appendChild(linkBtn);

      emptyView.appendChild(actions);
    } else {
      const hint = document.createElement('p');
      hint.textContent = 'Configure Obsidian vaults path in Settings > General';
      hint.style.cssText = 'font-size:12px;margin:0';
      emptyView.appendChild(hint);
    }

    noteView.appendChild(emptyView);
  }

  detailEl.appendChild(noteView);
}

async function openCreateNoteModal(shortcut, options = {}) {
  let actionBaseline = options.baseline || null;
  if (!actionBaseline) {
    try {
      actionBaseline = baselineFromSnapshot(await readContentSnapshot('snippet', shortcut));
    } catch (err) {
      showToast('Error preparing Obsidian export: ' + errorMessage(err), 'error');
      return;
    }
  }
  const form = document.createElement('div');
  form.style.cssText = 'display:flex;flex-direction:column;gap:12px;min-width:350px';

  // Vault selector
  const vaultLabel = document.createElement('label');
  vaultLabel.textContent = 'Vault:';
  vaultLabel.style.cssText = 'font-size:13px;font-weight:600;color:var(--text)';
  form.appendChild(vaultLabel);

  const vaultSelect = document.createElement('select');
  vaultSelect.style.cssText = 'padding:6px 10px;font-size:13px';
  form.appendChild(vaultSelect);

  // Folder selector
  const folderLabel = document.createElement('label');
  folderLabel.textContent = 'Folder:';
  folderLabel.style.cssText = 'font-size:13px;font-weight:600;color:var(--text)';
  form.appendChild(folderLabel);

  const folderSelect = document.createElement('select');
  folderSelect.style.cssText = 'padding:6px 10px;font-size:13px';
  form.appendChild(folderSelect);

  // Filename
  const fnLabel = document.createElement('label');
  fnLabel.textContent = 'Filename:';
  fnLabel.style.cssText = 'font-size:13px;font-weight:600;color:var(--text)';
  form.appendChild(fnLabel);

  const fnInput = document.createElement('input');
  fnInput.type = 'text';
  fnInput.value = shortcut.name;
  fnInput.placeholder = 'Note filename (without .md)';
  form.appendChild(fnInput);

  // Load vaults
  try {
    const vaults = await call('list_obsidian_vaults');
    if (vaults.length === 0) {
      showToast('No Obsidian vaults found at the configured path', 'error');
      return;
    }
    for (const v of vaults) {
      const opt = document.createElement('option');
      opt.value = v;
      opt.textContent = v;
      vaultSelect.appendChild(opt);
    }
    // Load folders for first vault
    await loadFolders(vaultSelect.value);
  } catch (err) {
    showToast('Error loading vaults: ' + err, 'error');
    return;
  }

  vaultSelect.addEventListener('change', () => loadFolders(vaultSelect.value));

  async function loadFolders(vault) {
    folderSelect.innerHTML = '';
    try {
      const folders = await call('list_obsidian_folders', { vault });
      for (const f of folders) {
        const opt = document.createElement('option');
        opt.value = f;
        opt.textContent = f;
        folderSelect.appendChild(opt);
      }
    } catch (err) { showToast('Error loading folders: ' + err, 'error'); }
  }

  showModal({
    title: 'Create Obsidian Note',
    body: form,
    onConfirm: async () => {
      const vault = vaultSelect.value;
      const folder = folderSelect.value;
      const filename = fnInput.value.trim();
      if (!filename) throw new Error('Filename is required');
      const result = await call('create_obsidian_note', {
        snippetId: shortcut.id, vault, folder, filename,
        expectedRevision: expectedRevision(actionBaseline),
      });
      const committed = committedSnapshot(result, 'snippet', shortcut.id);
      if (options.onCommitted) options.onCommitted(committed);
      showToast('Note created', 'success');
      detailTab = 'note';
      await loadShortcuts();
    },
  }).catch(() => {});
}

async function openLinkNoteModal(shortcut, options = {}) {
  let actionBaseline = options.baseline || null;
  if (!actionBaseline) {
    try {
      actionBaseline = baselineFromSnapshot(await readContentSnapshot('snippet', shortcut));
    } catch (err) {
      showToast('Error preparing Obsidian link: ' + errorMessage(err), 'error');
      return;
    }
  }
  const form = document.createElement('div');
  form.style.cssText = 'display:flex;flex-direction:column;gap:12px;min-width:350px';

  // Vault selector
  const vaultLabel = document.createElement('label');
  vaultLabel.textContent = 'Vault:';
  vaultLabel.style.cssText = 'font-size:13px;font-weight:600;color:var(--text)';
  form.appendChild(vaultLabel);

  const vaultSelect = document.createElement('select');
  vaultSelect.style.cssText = 'padding:6px 10px;font-size:13px';
  form.appendChild(vaultSelect);

  // File list
  const fileLabel = document.createElement('label');
  fileLabel.textContent = 'Note file:';
  fileLabel.style.cssText = 'font-size:13px;font-weight:600;color:var(--text)';
  form.appendChild(fileLabel);

  const fileSelect = document.createElement('select');
  fileSelect.style.cssText = 'padding:6px 10px;font-size:13px';
  fileSelect.size = 10;
  form.appendChild(fileSelect);

  // Load vaults
  try {
    const vaults = await call('list_obsidian_vaults');
    if (vaults.length === 0) {
      showToast('No Obsidian vaults found at the configured path', 'error');
      return;
    }
    for (const v of vaults) {
      const opt = document.createElement('option');
      opt.value = v;
      opt.textContent = v;
      vaultSelect.appendChild(opt);
    }
    await loadFiles(vaultSelect.value);
  } catch (err) {
    showToast('Error loading vaults: ' + err, 'error');
    return;
  }

  vaultSelect.addEventListener('change', () => loadFiles(vaultSelect.value));

  async function loadFiles(vault) {
    fileSelect.innerHTML = '';
    try {
      const files = await call('list_obsidian_files', { vault });
      for (const f of files) {
        const opt = document.createElement('option');
        opt.value = f;
        opt.textContent = f;
        fileSelect.appendChild(opt);
      }
    } catch (err) { showToast('Error loading files: ' + err, 'error'); }
  }

  showModal({
    title: 'Link Existing Note',
    body: form,
    onConfirm: async () => {
      const vault = vaultSelect.value;
      const file = fileSelect.value;
      if (!file) throw new Error('Select a note file');
      const notePath = vault + '/' + file;
      const result = await call('link_obsidian_note', {
        snippetId: shortcut.id,
        notePath,
        expectedRevision: expectedRevision(actionBaseline),
      });
      const committed = committedSnapshot(result, 'snippet', shortcut.id);
      if (options.onCommitted) options.onCommitted(committed);
      showToast('Note linked', 'success');
      detailTab = 'note';
      await loadShortcuts();
    },
  }).catch(() => {});
}

function renderSnippetTopPanel() {
  if (!topPanelsEl) return;
  topPanelsEl.innerHTML = '';
  topPanelsEl.style.display = showTagsPanel || showPinnedPanel ? 'flex' : 'none';
  tagsPanelEl = null;
  pinnedPanelEl = null;

  if (showTagsPanel) {
    tagsPanelEl = document.createElement('div');
    tagsPanelEl.className = 'snippet-tags-panel snippet-panel-row';
    topPanelsEl.appendChild(tagsPanelEl);
    renderTagPanel();
  }

  if (showPinnedPanel) {
    pinnedPanelEl = document.createElement('div');
    pinnedPanelEl.className = 'snippet-pinned-panel snippet-panel-row';
    topPanelsEl.appendChild(pinnedPanelEl);
    renderPinnedSnippetPanel();
  }
}

function renderPinnedSnippetPanel() {
  if (!pinnedPanelEl) return;
  pinnedPanelEl.innerHTML = '';

  const pinned = allShortcuts
    .filter(shortcut => shortcut && shortcut.is_pinned)
    .sort((a, b) => (
      (Number(a.pinned_sort_order) || 0) - (Number(b.pinned_sort_order) || 0)
      || compareShortcutNames(a, b)
    ));

  if (!pinned.length) {
    const empty = document.createElement('span');
    empty.className = 'snippet-panel-empty';
    empty.textContent = 'No pinned snippets';
    pinnedPanelEl.appendChild(empty);
    return;
  }

  for (const shortcut of pinned) {
    const chip = document.createElement('button');
    chip.type = 'button';
    chip.className = 'snippet-pinned-chip';
    chip.title = shortcut.name || '(untitled)';
    chip.dataset.snippetId = String(shortcut.id);

    const icon = document.createElement('span');
    icon.className = 'snippet-pinned-chip-icon';
    icon.textContent = '📌';
    chip.appendChild(icon);

    const label = document.createElement('span');
    label.className = 'snippet-pinned-chip-label';
    label.textContent = shortcut.name || '(untitled)';
    chip.appendChild(label);

    chip.addEventListener('click', (event) => {
      if (chip.dataset.dragSuppressClick === '1') {
        event.preventDefault();
        event.stopPropagation();
        delete chip.dataset.dragSuppressClick;
        return;
      }
      openPinnedSnippet(shortcut.id);
    });
    pinnedPanelEl.appendChild(chip);
  }

  installWrappedChipDnd(pinnedPanelEl, {
    chipSelector: '.snippet-pinned-chip',
    datasetKey: 'snippetId',
    placeholderClass: 'snippet-chip-dnd-placeholder',
    sourceClass: 'snippet-chip-dnd-source',
    onReorder: async (ids) => {
      try {
        const baselines = ids.map(id => pinnedSnippetBaselines.get(Number(id)));
        if (baselines.some(baseline => !baseline)) {
          throw new Error('Displayed pinned-snippet revisions are no longer available');
        }
        await call('reorder_pinned_shortcuts', {
          ids,
          expectedRevisions: expectedRevisions(baselines),
        });
      } catch (err) {
        showToast('Failed to reorder pinned snippets: ' + errorMessage(err), 'error');
      } finally {
        await loadShortcuts();
      }
    },
  });
}

async function openPinnedSnippet(shortcutId) {
  await openShortcutById(shortcutId, { tab: 'code', preserveFilters: false });
}

async function openShortcutById(shortcutId, {
  pushHistory = true,
  clearForward = true,
  tab = 'code',
  preserveFilters = true,
} = {}) {
  const shortcut = allShortcuts.find(s => Number(s.id) === Number(shortcutId));
  if (!shortcut) return false;

  const current = captureCurrentHistoryEntry();
  if (pushHistory && current && Number(current.id) !== Number(shortcut.id)) {
    pushSnippetHistoryEntry(snippetHistoryBack, current);
    if (clearForward) snippetHistoryForward = [];
  }

  let targetInCurrentList = shortcuts.some(item => Number(item.id) === Number(shortcut.id));
  if (!preserveFilters || !targetInCurrentList) {
    selectedTagId = null;
    currentQuery = '';
    if (searchInputEl) searchInputEl.value = '';
    shortcuts = allShortcuts.filter(item => matchesSnippetSearch(item, '', searchScope));
    targetInCurrentList = true;
    renderSnippetTopPanel();
  }

  applyShortcutSort(getShortcutKey(shortcut));
  detailTab = tab || 'code';
  renderList();
  renderDetail();
  return targetInCurrentList;
}

function renderTagPanel() {
  if (!tagsPanelEl) return;
  tagsPanelEl.innerHTML = '';

  if (tags.length === 0 && selectedTagId === null) {
    // Show only the "+" button when no tags exist
  }

  tags.forEach(tag => {
    const btn = document.createElement('button');
    const isSelected = Number(selectedTagId) === Number(tag.id);
    btn.type = 'button';
    btn.className = 'snippet-tag-chip' + (isSelected ? ' active' : '');
    btn.dataset.tagId = String(tag.id);
    btn.style.setProperty('--snippet-tag-color', tag.color || 'var(--accent)');
    btn.title = tag.name;

    const dot = document.createElement('span');
    dot.className = 'snippet-tag-chip-dot';
    btn.appendChild(dot);

    const label = document.createElement('span');
    label.className = 'snippet-tag-chip-label';
    label.textContent = tag.name;
    btn.appendChild(label);

    btn.addEventListener('click', (event) => {
      if (btn.dataset.dragSuppressClick === '1') {
        event.preventDefault();
        event.stopPropagation();
        delete btn.dataset.dragSuppressClick;
        return;
      }
      selectedTagId = isSelected ? null : tag.id;
      selectedIndex = -1;
      loadShortcuts();
    });
    tagsPanelEl.appendChild(btn);
  });

  // Clear selection button (only if a tag is selected)
  if (selectedTagId !== null) {
    const clearBtn = document.createElement('button');
    clearBtn.type = 'button';
    clearBtn.className = 'snippet-tag-clear';
    clearBtn.textContent = '×';
    clearBtn.title = 'Clear tag filter';
    clearBtn.addEventListener('click', () => {
      selectedTagId = null;
      selectedIndex = -1;
      loadShortcuts();
    });
    tagsPanelEl.appendChild(clearBtn);
  }

  // "+" manage tags button
  const addBtn = document.createElement('button');
  addBtn.type = 'button';
  addBtn.className = 'snippet-tag-manage';
  addBtn.textContent = '+';
  addBtn.title = 'Manage tags';
  addBtn.addEventListener('click', openTagManager);
  tagsPanelEl.appendChild(addBtn);

  installWrappedChipDnd(tagsPanelEl, {
    chipSelector: '.snippet-tag-chip',
    datasetKey: 'tagId',
    placeholderClass: 'snippet-chip-dnd-placeholder',
    sourceClass: 'snippet-chip-dnd-source',
    onReorder: async (ids) => {
      await persistSnippetTagOrder(ids);
      await loadShortcuts();
    },
  });
}

function tagSortOrder(tag) {
  const value = tag?.sort_order ?? tag?.sortOrder ?? 0;
  const n = Number(value);
  return Number.isFinite(n) ? n : 0;
}

function sortSnippetTags(items) {
  return [...(items || [])].sort((a, b) => (
    tagSortOrder(a) - tagSortOrder(b)
    || String(a?.name || '').localeCompare(String(b?.name || ''))
    || Number(a?.id || 0) - Number(b?.id || 0)
  ));
}

async function persistSnippetTagOrder(ids) {
  const order = new Map(ids.map((id, index) => [Number(id), index]));
  const updates = tags
    .filter(tag => order.has(Number(tag.id)))
    .map(tag => call('update_snippet_tag', {
      id: tag.id,
      name: tag.name,
      patterns: tag.patterns || '[]',
      color: tag.color || '#388bfd',
      sortOrder: order.get(Number(tag.id)),
    }));
  await Promise.all(updates);
}

function openKeyCloudModal() {
  const fingerprint = getKeyCloudFingerprint();
  const algorithm = keyCloudAlgorithm;
  const cached = readStoredKeyCloudCache({ allowStale: true, algorithm });
  const validCache = cached?.fingerprint === fingerprint ? cached : null;
  const body = document.createElement('div');
  body.className = 'snippet-key-cloud-modal';
  let unsubscribeProgress = null;

  if (validCache) {
    renderKeyCloudLayout(body, validCache);
  } else if (cached?.nodes?.length) {
    renderKeyCloudLayout(body, cached, { stale: true });
  } else {
    renderKeyCloudProgress(body, keyCloudProgress);
  }

  const modalPromise = showModal({
    title: 'Key Cloud',
    body,
    onConfirm: async () => {},
  });
  const modal = body.closest('.modal');
  if (modal) {
    modal.classList.add('snippet-key-cloud-shell');
    const cancelBtn = modal.querySelector('.modal-actions .btn-secondary');
    const confirmBtn = modal.querySelector('.modal-actions button:last-child');
    if (cancelBtn) cancelBtn.style.display = 'none';
    if (confirmBtn) confirmBtn.textContent = 'Close';
  }
  modalPromise.catch(() => {}).finally(() => {
    if (unsubscribeProgress) unsubscribeProgress();
  });

  if (!validCache) {
    unsubscribeProgress = subscribeKeyCloudProgress(progress => {
      if (!body.isConnected || body.querySelector('.snippet-key-cloud')) return;
      renderKeyCloudProgress(body, progress);
    });
    getKeyCloudLayoutCache({ force: !cached || cached.fingerprint !== fingerprint, algorithm })
      .then(cache => {
        if (body.isConnected && cache.algorithm === keyCloudAlgorithm) renderKeyCloudLayout(body, cache);
      })
      .catch(err => {
        if (body.isConnected) renderKeyCloudError(body, err);
      });
  }
}

function createKeyCloudAlgorithmSelect(onChange) {
  const select = document.createElement('select');
  select.className = 'snippet-key-cloud-algorithm';
  select.title = 'Cloud layout algorithm';
  [
    ['dense', 'Dense'],
    ['fast', 'Fast'],
  ].forEach(([value, label]) => {
    const option = document.createElement('option');
    option.value = value;
    option.textContent = label;
    select.appendChild(option);
  });
  select.value = keyCloudAlgorithm;
  select.addEventListener('change', () => {
    writeKeyCloudAlgorithm(select.value);
    keyCloudCache = null;
    onChange?.(select.value);
  });
  return select;
}

function rebuildKeyCloudInBody(body, algorithm) {
  renderKeyCloudProgress(body, {
    status: 'building',
    percent: 1,
    message: `Preparing ${getKeyCloudAlgorithmLabel(algorithm).toLowerCase()} key cloud...`,
  });
  getKeyCloudLayoutCache({ force: true, algorithm })
    .then(cache => {
      if (body.isConnected && cache.algorithm === keyCloudAlgorithm) renderKeyCloudLayout(body, cache);
    })
    .catch(err => {
      if (body.isConnected) renderKeyCloudError(body, err);
    });
}

function renderKeyCloudProgress(body, progress) {
  body.innerHTML = '';
  const controls = document.createElement('div');
  controls.className = 'snippet-key-cloud-controls';

  const summary = document.createElement('span');
  summary.className = 'snippet-key-cloud-summary';
  summary.textContent = 'Building layout';
  controls.appendChild(summary);
  controls.appendChild(createKeyCloudAlgorithmSelect(algorithm => rebuildKeyCloudInBody(body, algorithm)));
  body.appendChild(controls);

  const box = document.createElement('div');
  box.className = 'snippet-key-cloud-progress';

  const label = document.createElement('div');
  label.className = 'snippet-key-cloud-progress-label';
  label.textContent = progress.message || 'Building key cloud...';
  box.appendChild(label);

  const bar = document.createElement('div');
  bar.className = 'snippet-key-cloud-progress-bar';
  const fill = document.createElement('div');
  fill.className = 'snippet-key-cloud-progress-fill';
  fill.style.width = Math.max(0, Math.min(100, progress.percent || 0)) + '%';
  bar.appendChild(fill);
  box.appendChild(bar);

  const pct = document.createElement('div');
  pct.className = 'snippet-key-cloud-progress-percent';
  pct.textContent = Math.round(progress.percent || 0) + '%';
  box.appendChild(pct);

  body.appendChild(box);
}

function renderKeyCloudError(body, err) {
  body.innerHTML = '';
  const empty = document.createElement('p');
  empty.className = 'snippet-key-cloud-empty';
  empty.textContent = 'Failed to build key cloud: ' + String(err?.message || err);
  body.appendChild(empty);
}

function renderKeyCloudLayout(body, cache, { stale = false } = {}) {
  body.innerHTML = '';
  const nodes = cache.nodes || [];

  if (nodes.length === 0) {
    const empty = document.createElement('p');
    empty.className = 'snippet-key-cloud-empty';
    empty.textContent = 'No snippet keys found';
    body.appendChild(empty);
    return;
  }

  const controls = document.createElement('div');
  controls.className = 'snippet-key-cloud-controls';

  const summary = document.createElement('span');
  summary.className = 'snippet-key-cloud-summary';
  summary.textContent = `${nodes.length} keys · ${getKeyCloudAlgorithmLabel(cache.algorithm)}${stale ? ' · updating...' : ''}`;
  controls.appendChild(summary);
  controls.appendChild(createKeyCloudAlgorithmSelect(algorithm => rebuildKeyCloudInBody(body, algorithm)));

  const zoomOut = document.createElement('button');
  zoomOut.type = 'button';
  zoomOut.className = 'snippet-key-cloud-zoom-out';
  zoomOut.textContent = '−';
  zoomOut.title = 'Zoom out';
  controls.appendChild(zoomOut);

  const zoomLabel = document.createElement('span');
  zoomLabel.className = 'snippet-key-cloud-zoom-label';
  zoomLabel.textContent = '100%';
  controls.appendChild(zoomLabel);

  const zoomIn = document.createElement('button');
  zoomIn.type = 'button';
  zoomIn.className = 'snippet-key-cloud-zoom-in';
  zoomIn.textContent = '+';
  zoomIn.title = 'Zoom in';
  controls.appendChild(zoomIn);

  const fitBtn = document.createElement('button');
  fitBtn.type = 'button';
  fitBtn.className = 'snippet-key-cloud-fit';
  fitBtn.textContent = 'Fit';
  fitBtn.title = 'Fit to window';
  controls.appendChild(fitBtn);
  body.appendChild(controls);

  const viewport = document.createElement('div');
  viewport.className = 'snippet-key-cloud-viewport';
  const cloud = document.createElement('div');
  cloud.className = 'snippet-key-cloud';
  const tooltip = document.createElement('div');
  tooltip.className = 'snippet-key-tooltip';
  viewport.appendChild(cloud);
  viewport.appendChild(tooltip);
  body.appendChild(viewport);

  nodes.forEach(item => {
    const bubble = document.createElement('button');
    bubble.type = 'button';
    bubble.className = 'snippet-key-bubble';
    bubble.dataset.key = item.key;
    bubble.dataset.count = String(item.count);
    bubble.title = `${item.key} · ${item.count} snippets`;
    bubble.style.width = item.size + 'px';
    bubble.style.height = item.size + 'px';
    bubble.style.left = (item.x - item.size / 2) + 'px';
    bubble.style.top = (item.y - item.size / 2) + 'px';
    bubble.style.borderColor = item.color;
    bubble.style.color = item.color;
    bubble.style.background = item.color + '20';

    const key = document.createElement('span');
    key.className = 'snippet-key-bubble-key';
    key.style.fontSize = getKeyBubbleFontSize(item.size, item.key) + 'px';
    key.textContent = item.key;
    bubble.appendChild(key);

    const count = document.createElement('span');
    count.className = 'snippet-key-bubble-count';
    count.textContent = String(item.count);
    bubble.appendChild(count);

    bubble.addEventListener('click', () => {
      bubble.closest('.modal-overlay')
        ?.querySelector('.modal-actions button:last-child')
        ?.click();
      applyKeySearch(item.key).catch(err => showToast('Error: ' + err, 'error'));
    });
    bubble.addEventListener('mouseenter', event => {
      tooltip.replaceChildren(
        Object.assign(document.createElement('span'), { textContent: item.key }),
        Object.assign(document.createElement('em'), { textContent: `${item.count} snippets` }),
      );
      moveKeyCloudTooltip(tooltip, event);
      tooltip.classList.add('visible');
    });
    bubble.addEventListener('mousemove', event => moveKeyCloudTooltip(tooltip, event));
    bubble.addEventListener('mouseleave', () => tooltip.classList.remove('visible'));

    cloud.appendChild(bubble);
  });

  setupKeyCloudViewport({ viewport, cloud, nodes, zoomLabel, zoomIn, zoomOut, fitBtn });
}

function moveKeyCloudTooltip(tooltip, event) {
  tooltip.style.left = event.clientX + 'px';
  tooltip.style.top = event.clientY + 'px';
}

function setupKeyCloudViewport({ viewport, cloud, nodes, zoomLabel, zoomIn, zoomOut, fitBtn }) {
  let scale = 1;
  let panX = 0;
  let panY = 0;
  let dragging = false;
  let start = null;

  function applyTransform() {
    cloud.style.transform = `translate(${panX}px, ${panY}px) scale(${scale})`;
    zoomLabel.textContent = Math.round(scale * 100) + '%';
  }

  function fit() {
    const xs = nodes.flatMap(item => [item.x - item.size / 2, item.x + item.size / 2]);
    const ys = nodes.flatMap(item => [item.y - item.size / 2, item.y + item.size / 2]);
    const width = Math.max(...xs) - Math.min(...xs);
    const height = Math.max(...ys) - Math.min(...ys);
    const centerX = (Math.min(...xs) + Math.max(...xs)) / 2;
    const centerY = (Math.min(...ys) + Math.max(...ys)) / 2;
    scale = Math.min(1.18, Math.max(0.34, Math.min(
      (viewport.clientWidth - 36) / Math.max(1, width),
      (viewport.clientHeight - 36) / Math.max(1, height),
    )));
    panX = -centerX * scale;
    panY = -centerY * scale;
    applyTransform();
  }

  function zoomBy(factor, clientX = viewport.clientWidth / 2, clientY = viewport.clientHeight / 2) {
    const previous = scale;
    scale = Math.max(0.32, Math.min(3, scale * factor));
    const rect = viewport.getBoundingClientRect();
    const x = clientX - rect.left - viewport.clientWidth / 2;
    const y = clientY - rect.top - viewport.clientHeight / 2;
    panX = x - (x - panX) * (scale / previous);
    panY = y - (y - panY) * (scale / previous);
    applyTransform();
  }

  viewport.addEventListener('wheel', event => {
    event.preventDefault();
    zoomBy(event.deltaY < 0 ? 1.12 : 0.89, event.clientX, event.clientY);
  }, { passive: false });

  viewport.addEventListener('pointerdown', event => {
    if (event.target.closest('.snippet-key-bubble')) return;
    dragging = true;
    viewport.classList.add('dragging');
    start = { x: event.clientX, y: event.clientY, panX, panY };
    viewport.setPointerCapture(event.pointerId);
  });
  viewport.addEventListener('pointermove', event => {
    if (!dragging || !start) return;
    panX = start.panX + event.clientX - start.x;
    panY = start.panY + event.clientY - start.y;
    applyTransform();
  });
  function endDrag() {
    dragging = false;
    start = null;
    viewport.classList.remove('dragging');
  }
  viewport.addEventListener('pointerup', endDrag);
  viewport.addEventListener('pointercancel', endDrag);

  zoomIn.addEventListener('click', () => zoomBy(1.18));
  zoomOut.addEventListener('click', () => zoomBy(0.85));
  fitBtn.addEventListener('click', fit);
  requestAnimationFrame(fit);
}

function openTagManager() {
  const body = document.createElement('div');
  body.style.cssText = 'display:flex;flex-direction:column;gap:12px;min-width:380px';

  // Existing tags list
  const listDiv = document.createElement('div');
  listDiv.style.cssText = 'display:flex;flex-direction:column;gap:6px;max-height:200px;overflow-y:auto';

  function renderTagList() {
    listDiv.innerHTML = '';
    tags.forEach(tag => {
      const row = document.createElement('div');
      row.style.cssText = 'display:flex;align-items:center;gap:8px;padding:4px 0';

      const dot = document.createElement('span');
      dot.style.cssText = `width:12px;height:12px;border-radius:50%;background:${tag.color};flex-shrink:0`;
      row.appendChild(dot);

      const nameSpan = document.createElement('span');
      nameSpan.style.cssText = 'flex:1;font-size:13px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap';
      nameSpan.textContent = tag.name;
      row.appendChild(nameSpan);

      const patternsSpan = document.createElement('span');
      patternsSpan.style.cssText = 'font-size:11px;color:var(--text-muted);max-width:120px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap';
      try {
        patternsSpan.textContent = JSON.parse(tag.patterns).join(', ');
      } catch { patternsSpan.textContent = tag.patterns; }
      row.appendChild(patternsSpan);

      const editBtn = document.createElement('button');
      editBtn.textContent = 'Edit';
      editBtn.style.cssText = 'padding:2px 8px;font-size:11px';
      editBtn.className = 'btn-secondary';
      editBtn.addEventListener('click', () => fillForm(tag));
      row.appendChild(editBtn);

      const delBtn = document.createElement('button');
      delBtn.textContent = 'Del';
      delBtn.style.cssText = 'padding:2px 8px;font-size:11px';
      delBtn.className = 'btn-danger';
      delBtn.addEventListener('click', async () => {
        try {
          await call('delete_snippet_tag', { id: tag.id });
          if (Number(selectedTagId) === Number(tag.id)) selectedTagId = null;
          tags = sortSnippetTags(await call('list_snippet_tags'));
          renderTagList();
          renderTagPanel();
          showToast('Tag deleted', 'success');
        } catch (err) { showToast('Error: ' + err, 'error'); }
      });
      row.appendChild(delBtn);

      listDiv.appendChild(row);
    });

    if (tags.length === 0) {
      const empty = document.createElement('p');
      empty.textContent = 'No tags yet';
      empty.style.cssText = 'text-align:center;color:var(--text-muted);font-size:12px;margin:8px 0';
      listDiv.appendChild(empty);
    }
  }

  body.appendChild(listDiv);

  // Separator
  const sep = document.createElement('div');
  sep.style.cssText = 'border-top:1px solid var(--border);margin:4px 0';
  body.appendChild(sep);

  // Add/edit form
  const formTitle = document.createElement('div');
  formTitle.textContent = 'Add tag';
  formTitle.style.cssText = 'font-size:13px;font-weight:600;color:var(--text)';
  body.appendChild(formTitle);

  const form = document.createElement('div');
  form.style.cssText = 'display:flex;flex-direction:column;gap:8px';

  const nameInput = document.createElement('input');
  nameInput.type = 'text';
  nameInput.placeholder = 'Tag name';
  form.appendChild(nameInput);

  const patternsInput = document.createElement('input');
  patternsInput.type = 'text';
  patternsInput.placeholder = 'Patterns (comma-separated, e.g. af_*, airflow_*)';
  form.appendChild(patternsInput);

  const colorRow = document.createElement('div');
  colorRow.style.cssText = 'display:flex;align-items:center;gap:8px';
  const colorLabel = document.createElement('span');
  colorLabel.textContent = 'Color:';
  colorLabel.style.cssText = 'font-size:12px;color:var(--text-muted)';
  colorRow.appendChild(colorLabel);
  const colorInput = document.createElement('input');
  colorInput.type = 'color';
  colorInput.value = '#388bfd';
  colorInput.style.cssText = 'width:40px;height:28px;padding:0;border:none;cursor:pointer';
  colorRow.appendChild(colorInput);
  form.appendChild(colorRow);

  let editingId = null;
  let editingTagOrder = null;

  const saveBtn = document.createElement('button');
  saveBtn.textContent = 'Save tag';
  saveBtn.style.cssText = 'padding:4px 16px;font-size:12px;align-self:flex-start';
  saveBtn.addEventListener('click', async () => {
    const name = nameInput.value.trim();
    const rawPatterns = patternsInput.value.trim();
    const color = colorInput.value;

    if (!name) { showToast('Name is required', 'error'); return; }
    if (!rawPatterns) { showToast('At least one pattern is required', 'error'); return; }

    const patternsArr = rawPatterns.split(',').map(p => p.trim()).filter(Boolean);
    const patterns = JSON.stringify(patternsArr);

    try {
      if (editingId !== null) {
        const existing = tags.find(tag => Number(tag.id) === Number(editingId));
        const sortOrder = editingTagOrder ?? tagSortOrder(existing);
        await call('update_snippet_tag', { id: editingId, name, patterns, color, sortOrder });
        showToast('Tag updated', 'success');
      } else {
        const maxOrder = tags.reduce((max, tag) => Math.max(max, tagSortOrder(tag)), -1);
        await call('create_snippet_tag', { name, patterns, color, sortOrder: maxOrder + 1 });
        showToast('Tag created', 'success');
      }
      tags = sortSnippetTags(await call('list_snippet_tags'));
      renderTagList();
      renderTagPanel();
      clearForm();
    } catch (err) { showToast('Error: ' + err, 'error'); }
  });
  form.appendChild(saveBtn);
  body.appendChild(form);

  function fillForm(tag) {
    editingId = tag.id;
    editingTagOrder = tagSortOrder(tag);
    nameInput.value = tag.name;
    try {
      patternsInput.value = JSON.parse(tag.patterns).join(', ');
    } catch { patternsInput.value = tag.patterns; }
    colorInput.value = tag.color;
    formTitle.textContent = 'Edit tag';
    saveBtn.textContent = 'Update tag';
  }

  function clearForm() {
    editingId = null;
    editingTagOrder = null;
    nameInput.value = '';
    patternsInput.value = '';
    colorInput.value = '#388bfd';
    formTitle.textContent = 'Add tag';
    saveBtn.textContent = 'Save tag';
  }

  renderTagList();

  showModal({
    title: 'Manage Snippet Tags',
    body,
    onConfirm: async () => {
      await loadShortcuts();
    },
  }).catch(() => {});
}

function onKeydown(e) {
  if (!listEl || !listEl.offsetParent) return;
  const activeTag = document.activeElement?.tagName?.toLowerCase();
  if (document.querySelector('.modal-overlay')) return;
  if (activeTag === 'textarea') return;

  if (e.key === 'ArrowDown') {
    e.preventDefault();
    if (shortcuts.length === 0) return;
    selectedIndex = Math.min(selectedIndex + 1, shortcuts.length - 1);
    detailTab = 'code';
    renderList();
    renderDetail();
    scrollToSelected();
  } else if (e.key === 'ArrowUp') {
    e.preventDefault();
    if (shortcuts.length === 0) return;
    selectedIndex = Math.max(selectedIndex - 1, 0);
    detailTab = 'code';
    renderList();
    renderDetail();
    scrollToSelected();
  } else if (e.key === 'Enter' && activeTag !== 'input') {
    e.preventDefault();
    if (selectedIndex >= 0 && selectedIndex < shortcuts.length) {
      copyAndHide(shortcuts[selectedIndex].value);
    }
  }
}

function scrollToSelected() {
  if (selectedIndex < 0 || !listEl) return;
  const items = listEl.children;
  if (items[selectedIndex]) {
    items[selectedIndex].scrollIntoView({ block: 'nearest' });
  }
}

function enhanceMarkdownCodeBlocks(root) {
  root.querySelectorAll('pre').forEach(pre => {
    if (pre.querySelector('.markdown-code-header')) return;
    const code = pre.querySelector('code');
    const lang = getCodeBlockLanguage(code);
    const group = getCodeLanguageGroup(lang);

    pre.classList.add('markdown-code-block', `markdown-code-lang-${group}`);

    const header = document.createElement('span');
    header.className = 'markdown-code-header';

    const label = document.createElement('span');
    label.className = 'markdown-code-lang';
    const dot = document.createElement('span');
    dot.className = 'markdown-code-lang-dot';
    const text = document.createElement('span');
    text.textContent = lang;
    label.appendChild(dot);
    label.appendChild(text);

    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'markdown-code-copy';
    btn.textContent = '⧉';
    btn.title = 'Copy code block';
    btn.addEventListener('click', async (e) => {
      e.preventDefault();
      e.stopPropagation();
      const text = code ? code.textContent : pre.textContent;
      try {
        await navigator.clipboard.writeText(text);
        showToast('Copied to clipboard', 'success');
      } catch (err) {
        showToast('Failed to copy: ' + err, 'error');
      }
    });
    header.appendChild(label);
    header.appendChild(btn);
    pre.insertBefore(header, pre.firstChild);
  });
}

function getCodeBlockLanguage(code) {
  if (!code) return 'plain';
  const match = String(code.className || '').match(/(?:^|\s)language-([^\s]+)/);
  return match ? match[1].toLowerCase() : 'plain';
}

function getCodeLanguageGroup(lang) {
  const groups = {
    shell: ['bash', 'sh', 'zsh', 'shell'],
    sql: ['sql', 'postgres', 'postgresql', 'mysql', 'sqlite'],
    web: ['html', 'xml', 'css', 'scss'],
    js: ['js', 'javascript', 'ts', 'typescript', 'json'],
    python: ['python', 'py'],
    rust: ['rust', 'rs'],
    backend: ['go', 'java', 'kotlin', 'swift', 'php', 'ruby', 'rb', 'c', 'cpp', 'cs'],
    config: ['yaml', 'yml', 'toml', 'ini', 'dockerfile', 'markdown', 'md', 'plain'],
  };
  for (const [group, aliases] of Object.entries(groups)) {
    if (aliases.includes(lang)) return group;
  }
  return 'other';
}

// Strip Markdown code fences before copying. Removes:
//   - whole lines consisting of triple-backticks (with optional language
//     tag and leading indent) — both opening and closing fences;
//   - wrapping single backticks when the entire (trimmed) snippet is
//     a single inline `code` span.
// Inner content, surrounding prose and intentional blank lines are kept.
function stripMarkdownFences(text) {
  if (typeof text !== 'string' || !text) return text;
  let s = text.replace(/^[ \t]*```[^\n]*(\n|$)/gm, '');
  const trimmed = s.trim();
  if (
    trimmed.length >= 2 &&
    trimmed.startsWith('`') &&
    trimmed.endsWith('`') &&
    !trimmed.slice(1, -1).includes('`')
  ) {
    s = trimmed.slice(1, -1);
  }
  return s;
}

async function copyToClipboard(text) {
  try {
    await navigator.clipboard.writeText(stripMarkdownFences(text));
    showToast('Copied to clipboard', 'success');
  } catch (err) {
    showToast('Failed to copy: ' + err, 'error');
  }
}

async function copyAndHide(text) {
  try {
    await navigator.clipboard.writeText(stripMarkdownFences(text));
    await call('hide_and_sync');
  } catch (err) {
    showToast('Failed to copy: ' + err, 'error');
  }
}

async function toggleShortcutPinned(shortcut) {
  if (!shortcut?.id) return;
  try {
    const snapshot = await readContentSnapshot('snippet', shortcut);
    await call('set_shortcut_pinned', {
      id: shortcut.id,
      isPinned: !shortcut.is_pinned,
      expectedRevision: expectedRevision(baselineFromSnapshot(snapshot)),
    });
    showToast(shortcut.is_pinned ? 'Snippet unpinned' : 'Snippet pinned', 'success');
    await loadShortcuts();
  } catch (err) {
    showToast('Failed to update pin: ' + errorMessage(err), 'error');
  }
}

function focusWhenVisible(el) {
  setTimeout(() => {
    try {
      el.focus();
      if (typeof el.select === 'function') el.select();
    } catch {}
  }, 0);
}

function openEditor(shortcut, options = {}) {
  const isEdit = shortcut !== null;
  let recordModel = shortcut;
  let editorBaseline = options.baseline || null;
  let committedEditorSnapshot = isEdit ? snippetSnapshotFromShortcut(shortcut) : emptySnippetSnapshot();
  const draftSnapshot = options.draftSnapshot ? normalizeEditorSnapshot(options.draftSnapshot) : null;
  const editorSnapshot = draftSnapshot || committedEditorSnapshot;
  let draftKey = getSnippetDraftKey(recordModel, editorBaseline);
  const sourceDraftKey = options.sourceDraftKey || null;

  const form = document.createElement('div');
  form.style.cssText = 'display:flex;flex-direction:column;gap:12px';

  const nameInput = document.createElement('input');
  nameInput.type = 'text';
  nameInput.placeholder = 'Name';
  nameInput.value = editorSnapshot.name;
  form.appendChild(nameInput);

  const valueInput = document.createElement('textarea');
  valueInput.placeholder = 'Value (text to copy)';
  valueInput.rows = 6;
  valueInput.value = editorSnapshot.value;
  form.appendChild(valueInput);
  attachToolbar(valueInput, { enableImageUpload: true });

  let descExpanded = options.descExpanded ?? false;

  const descSection = document.createElement('div');
  descSection.className = 'snippet-editor-desc-section';
  descSection.style.cssText = 'display:flex;flex-direction:column;gap:0';

  const descToggle = document.createElement('button');
  descToggle.type = 'button';
  descToggle.className = 'snippet-editor-desc-toggle';
  descToggle.style.cssText = 'display:flex;align-items:center;gap:6px;padding:6px 8px;background:var(--bg-secondary);border:1px solid var(--border);border-radius:6px;color:var(--text-muted);cursor:pointer;text-align:left';

  const descArrow = document.createElement('span');
  descArrow.textContent = '▶';
  descArrow.style.cssText = 'font-size:10px;transition:transform 0.15s';
  descToggle.appendChild(descArrow);

  const descLabel = document.createElement('span');
  descLabel.textContent = 'Description';
  descLabel.style.cssText = 'font-size:13px;font-weight:600;color:var(--text)';
  descToggle.appendChild(descLabel);

  const descBadge = document.createElement('span');
  descBadge.className = 'snippet-editor-desc-badge';
  descBadge.textContent = hasText(editorSnapshot.description) ? 'filled' : 'empty';
  descBadge.style.cssText = 'margin-left:auto;background:var(--bg-tertiary);padding:1px 6px;border-radius:8px;font-size:10px;color:var(--text-muted)';
  descToggle.appendChild(descBadge);

  const descBody = document.createElement('div');
  descBody.style.cssText = 'display:none;flex-direction:column';

  const descInput = document.createElement('textarea');
  descInput.placeholder = 'Description (optional — documentation, notes, context)';
  descInput.rows = 3;
  descInput.value = editorSnapshot.description;
  descBody.appendChild(descInput);
  attachToolbar(descInput, { enableImageUpload: true });

  function renderDescCollapse() {
    descArrow.style.transform = descExpanded ? 'rotate(90deg)' : '';
    descBody.style.display = descExpanded ? 'flex' : 'none';
  }

  descToggle.addEventListener('click', () => {
    descExpanded = !descExpanded;
    renderDescCollapse();
    if (descExpanded) focusWhenVisible(descInput);
  });

  descInput.addEventListener('input', () => {
    descBadge.textContent = hasText(descInput.value) ? 'filled' : 'empty';
    persistCurrentDraft();
  });

  descSection.appendChild(descToggle);
  descSection.appendChild(descBody);
  form.appendChild(descSection);
  renderDescCollapse();

  // Links section
  const linksLabel = document.createElement('div');
  linksLabel.textContent = 'Links:';
  linksLabel.style.cssText = 'font-size:13px;font-weight:600;color:var(--text);margin-top:4px';
  form.appendChild(linksLabel);

  const linksContainer = document.createElement('div');
  linksContainer.style.cssText = 'display:flex;flex-direction:column;gap:6px';
  form.appendChild(linksContainer);

  let currentLinks = editorSnapshot.links.map(link => ({ ...link }));

  function getCurrentSnapshot() {
    return normalizeEditorSnapshot({
      name: nameInput.value,
      value: valueInput.value,
      description: descInput.value,
      links: currentLinks,
    });
  }

  function persistCurrentDraft() {
    writeSnippetDraft(draftKey, getCurrentSnapshot(), committedEditorSnapshot, editorBaseline);
  }

  function adoptCommittedSnapshot(snapshot) {
    const previousDraftKey = draftKey;
    editorBaseline = baselineFromSnapshot(snapshot);
    recordModel = snapshot.model;
    editorController.identity = {
      id: recordModel?.id ?? null,
      uuid: recordModel?.uuid ?? null,
    };
    committedEditorSnapshot = snippetSnapshotFromShortcut(recordModel);
    draftKey = getSnippetDraftKey(recordModel, editorBaseline);
    if (previousDraftKey !== draftKey) clearSnippetDraft(previousDraftKey);
    if (sourceDraftKey !== draftKey) clearSnippetDraft(sourceDraftKey);
    persistCurrentDraft();
    return recordModel;
  }

  const conflict = document.createElement('div');
  conflict.className = 'snippet-editor-conflict';
  conflict.style.cssText = 'display:none;padding:7px 9px;border:1px solid var(--warning,#b8860b);border-radius:5px;color:var(--warning,#b8860b);font-size:12px';
  form.appendChild(conflict);

  let deferredFocus = null;
  let replacingForRefresh = false;
  const editorController = {
    refreshQueue: options.refreshQueue || {},
    identity: {
      id: recordModel?.id ?? null,
      uuid: recordModel?.uuid ?? null,
    },
    isDirty: () => !snippetSnapshotsEqual(getCurrentSnapshot(), committedEditorSnapshot),
    matchesSnapshot: snapshot => snapshot.record.revision === editorBaseline?.revision &&
      snapshot.profile_id === editorBaseline.profileId,
    showConflict: (message) => {
      conflict.textContent = message;
      conflict.style.display = '';
    },
    closeClean: (forRefresh = false) => {
      if (activeSnippetEditor !== editorController || editorController.isDirty()) return false;
      const overlay = form.closest('.modal-overlay');
      const cancel = [...(overlay?.querySelectorAll('.modal-actions button') || [])]
        .find(button => button.textContent.trim() === 'Cancel');
      if (!cancel || cancel.disabled) return false;
      replacingForRefresh = forRefresh;
      cancel.click();
      return true;
    },
    refreshFromSnapshot: async (snapshot, retry) => {
      const active = document.activeElement;
      let focusKey = active === nameInput ? 'name' : active === valueInput ? 'value' : active === descInput ? 'description' : null;
      if (linksContainer.contains(active) && active.dataset.linkPart) {
        const old = currentLinks[Number(active.dataset.linkIndex)];
        const equal = link => link.title === old?.title && link.url === old?.url;
        const next = snippetSnapshotFromShortcut(snapshot.model).links;
        if (currentLinks.filter(equal).length === 1 && next.filter(equal).length === 1) {
          focusKey = `link:${next.findIndex(equal)}:${active.dataset.linkPart}`;
        } else {
          // Embedded links have no stable IDs. Do not assign focus to a
          // different row by index when its identity cannot be verified.
          if (deferredFocus !== active) {
            deferredFocus = active;
            active.addEventListener('blur', () => {
              deferredFocus = null;
              if (activeSnippetEditor === editorController) retry();
            }, { once: true });
          }
          return;
        }
      }
      const selection = focusKey ? {
        focusKey,
        start:active.selectionStart, end:active.selectionEnd, direction:active.selectionDirection,
      } : null;
      if (!editorController.closeClean(true)) return;
      await new Promise(resolve => setTimeout(resolve, 0));
      if (activeSnippetEditor !== editorController) return;
      openEditor(snapshot.model, {
        refreshQueue: editorController.refreshQueue,
        baseline: baselineFromSnapshot(snapshot),
        descExpanded,
        selection,
      });
    },
  };
  activeSnippetEditor = editorController;

  function renderLinkRows() {
    linksContainer.innerHTML = '';
    currentLinks.forEach((link, idx) => {
      const row = document.createElement('div');
      row.style.cssText = 'display:flex;gap:6px;align-items:center';

      const titleIn = document.createElement('input');
      titleIn.type = 'text';
      titleIn.placeholder = 'Title';
      titleIn.dataset.linkIndex = String(idx);
      titleIn.dataset.linkPart = 'title';
      titleIn.value = link.title || '';
      titleIn.style.cssText = 'flex:1;min-width:0';
      titleIn.addEventListener('input', () => {
        currentLinks[idx].title = titleIn.value;
        persistCurrentDraft();
      });
      row.appendChild(titleIn);

      const urlIn = document.createElement('input');
      urlIn.type = 'text';
      urlIn.placeholder = 'URL';
      urlIn.dataset.linkIndex = String(idx);
      urlIn.dataset.linkPart = 'url';
      urlIn.value = link.url || '';
      urlIn.style.cssText = 'flex:2;min-width:0';
      urlIn.addEventListener('input', () => {
        currentLinks[idx].url = urlIn.value;
        persistCurrentDraft();
      });
      row.appendChild(urlIn);

      const removeBtn = document.createElement('button');
      removeBtn.className = 'btn-danger';
      removeBtn.textContent = '\u2715';
      removeBtn.style.cssText = 'padding:4px 8px;font-size:12px;flex-shrink:0';
      removeBtn.addEventListener('click', () => {
        currentLinks.splice(idx, 1);
        renderLinkRows();
        persistCurrentDraft();
      });
      row.appendChild(removeBtn);

      linksContainer.appendChild(row);
    });
  }

  renderLinkRows();

  const addLinkBtn = document.createElement('button');
  addLinkBtn.className = 'btn-secondary';
  addLinkBtn.textContent = '+ Add link';
  addLinkBtn.style.cssText = 'padding:4px 12px;font-size:12px;align-self:flex-start';
  addLinkBtn.addEventListener('click', () => {
    currentLinks.push({ title: '', url: '' });
    renderLinkRows();
    persistCurrentDraft();
  });
  form.appendChild(addLinkBtn);

  nameInput.addEventListener('input', persistCurrentDraft);
  valueInput.addEventListener('input', persistCurrentDraft);

  // Obsidian note actions
  if (isEdit && shortcut.obsidian_note && shortcut.obsidian_note.trim()) {
    const noteLabel = document.createElement('div');
    noteLabel.textContent = 'Obsidian note:';
    noteLabel.style.cssText = 'font-size:13px;font-weight:600;color:var(--text);margin-top:4px';
    form.appendChild(noteLabel);

    const noteRow = document.createElement('div');
    noteRow.style.cssText = 'display:flex;align-items:center;gap:8px';

    const noteSpan = document.createElement('span');
    noteSpan.textContent = shortcut.obsidian_note;
    noteSpan.style.cssText = 'font-size:12px;color:var(--text-muted);flex:1;overflow:hidden;text-overflow:ellipsis;white-space:nowrap';
    noteRow.appendChild(noteSpan);

    const unlinkBtn = document.createElement('button');
    unlinkBtn.className = 'btn-danger';
    unlinkBtn.textContent = 'Unlink';
    unlinkBtn.style.cssText = 'padding:2px 10px;font-size:11px;flex-shrink:0';
    unlinkBtn.addEventListener('click', async () => {
      if (activeSnippetEditor?.isDirty?.()) {
        showToast('Save snippet changes before changing its Obsidian link', 'error');
        return;
      }
      try {
        const result = await call('link_obsidian_note', {
          snippetId: recordModel.id,
          notePath: '',
          expectedRevision: expectedRevision(editorBaseline),
        });
        adoptCommittedSnapshot(committedSnapshot(result, 'snippet', recordModel.id));
        noteSpan.textContent = '(unlinked)';
        unlinkBtn.disabled = true;
        showToast('Note unlinked', 'success');
      } catch (err) { showToast('Error: ' + errorMessage(err), 'error'); }
    });
    noteRow.appendChild(unlinkBtn);

    form.appendChild(noteRow);
  } else if (isEdit && obsidianConfigured) {
    const noteLabel = document.createElement('div');
    noteLabel.textContent = 'Obsidian note:';
    noteLabel.style.cssText = 'font-size:13px;font-weight:600;color:var(--text);margin-top:4px';
    form.appendChild(noteLabel);

    const noteRow = document.createElement('div');
    noteRow.style.cssText = 'display:flex;align-items:center;gap:8px';

    const noteHint = document.createElement('span');
    noteHint.textContent = 'No linked note';
    noteHint.style.cssText = 'font-size:12px;color:var(--text-muted);flex:1';
    noteRow.appendChild(noteHint);

    const createNoteBtn = document.createElement('button');
    createNoteBtn.type = 'button';
    createNoteBtn.className = 'btn-secondary';
    createNoteBtn.textContent = 'Create note';
    createNoteBtn.style.cssText = 'padding:2px 10px;font-size:11px;flex-shrink:0';
    createNoteBtn.addEventListener('click', () => {
      if (activeSnippetEditor?.isDirty?.()) {
        showToast('Save snippet changes before exporting to Obsidian', 'error');
        return;
      }
      openCreateNoteModal(recordModel, {
        baseline: editorBaseline,
        onCommitted: committed => {
          const model = adoptCommittedSnapshot(committed);
          noteHint.textContent = model.obsidian_note || 'No linked note';
          createNoteBtn.disabled = true;
          linkNoteBtn.disabled = true;
        },
      });
    });
    noteRow.appendChild(createNoteBtn);

    const linkNoteBtn = document.createElement('button');
    linkNoteBtn.type = 'button';
    linkNoteBtn.className = 'btn-secondary';
    linkNoteBtn.textContent = 'Link existing';
    linkNoteBtn.style.cssText = 'padding:2px 10px;font-size:11px;flex-shrink:0';
    linkNoteBtn.addEventListener('click', () => {
      if (activeSnippetEditor?.isDirty?.()) {
        showToast('Save snippet changes before changing its Obsidian link', 'error');
        return;
      }
      openLinkNoteModal(recordModel, {
        baseline: editorBaseline,
        onCommitted: committed => {
          const model = adoptCommittedSnapshot(committed);
          noteHint.textContent = model.obsidian_note || 'No linked note';
          createNoteBtn.disabled = true;
          linkNoteBtn.disabled = true;
        },
      });
    });
    noteRow.appendChild(linkNoteBtn);

    form.appendChild(noteRow);
  }

  showModal({
    title: isEdit ? 'Edit Shortcut' : 'New Shortcut',
    body: form,
    onConfirm: async () => {
      const sent = getCurrentSnapshot();
      const name = sent.name.trim();
      const value = sent.value;
      const description = sent.description.trim();
      const links = JSON.stringify(sent.links.filter(link => link.url && link.url.trim()));

      if (!name) throw new Error('Name is required');
      if (!value) throw new Error('Value is required');

      try {
        const persisted = Boolean(recordModel?.id && editorBaseline);
        if (persisted) {
          const result = await call('update_shortcut', {
            id: recordModel.id,
            name,
            value,
            description,
            links,
            obsidianNote: recordModel.obsidian_note || '',
            expectedRevision: expectedRevision(editorBaseline),
          });
          const committed = committedSnapshot(result, 'snippet', recordModel.id);
          adoptCommittedSnapshot(committed);
          showToast('Shortcut updated', 'success');
        } else {
          const result = await call('create_shortcut', { name, value, description, links, obsidianNote: '' });
          const committed = committedSnapshot(result, 'snippet');
          adoptCommittedSnapshot(committed);
          showToast('Shortcut created', 'success');
        }
        const changedDuringSave = !snippetSnapshotsEqual(getCurrentSnapshot(), sent);
        if (changedDuringSave) {
          persistCurrentDraft();
          activeSnippetEditor?.showConflict('Saved an earlier version. Your newer draft remains open.');
          return false;
        }
        activeSnippetEditor = null;
        clearSnippetDraft(draftKey);
        clearSnippetDraft(sourceDraftKey);
        await loadShortcuts();
      } catch (err) {
        throw new Error('Error: ' + errorMessage(err));
      }
    },
    onCancel: async () => {
      if (snippetSnapshotsEqual(getCurrentSnapshot(), committedEditorSnapshot)) {
        if (!replacingForRefresh && activeSnippetEditor === editorController) activeSnippetEditor = null;
        return true;
      }
      const discard = await confirmDiscardSnippetChanges();
      if (!discard) return false;
      activeSnippetEditor = null;
      clearSnippetDraft(draftKey);
      clearSnippetDraft(sourceDraftKey);
      return true;
    },
  }).catch(() => {});
  if (options.selection) {
    const {focusKey, start, end, direction} = options.selection;
    const [, idx, part] = focusKey.split(':');
    const field = {name:nameInput, value:valueInput, description:descInput}[focusKey] ||
      linksContainer.querySelector(`[data-link-index="${idx}"][data-link-part="${part}"]`);
    if (field) {
      field.focus({ preventScroll: true });
      if (start != null) field.setSelectionRange(start, end, direction);
    }
  } else if (!isEdit && !draftSnapshot) {
    focusWhenVisible(nameInput);
  } else if (!isEdit && draftSnapshot) {
    setTimeout(() => {
      try {
        valueInput.focus();
        valueInput.setSelectionRange(valueInput.value.length, valueInput.value.length);
      } catch {}
    }, 0);
  }
}

async function confirmDelete(shortcut) {
  let snapshot;
  try {
    snapshot = await readContentSnapshot('snippet', shortcut);
  } catch (err) {
    showToast('Failed to prepare delete: ' + errorMessage(err), 'error');
    return;
  }
  const baseline = baselineFromSnapshot(snapshot);
  const msg = document.createElement('p');
  msg.textContent = `Delete "${shortcut.name}"?`;

  try {
    await showModal({
      title: 'Confirm Delete',
      body: msg,
      onConfirm: async () => {
        await call('delete_shortcut', {
          id: shortcut.id,
          expectedRevision: expectedRevision(baseline),
        });
      },
    });
  } catch {
    return;
  }
  showToast('Shortcut deleted', 'success');
  selectedIndex = Math.min(selectedIndex, shortcuts.length - 2);
  await loadShortcuts();
}
