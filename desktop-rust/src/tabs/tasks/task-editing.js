import { call } from '../../tauri-api.js';
import {
  baselineFromDraft,
  baselineFromSnapshot,
  committedSnapshot,
  draftEnvelope,
  draftMatchesIdentity,
  errorMessage,
  expectedRevision,
  expectedRevisions,
  requireSnapshot,
} from '../../content-revisions.js';

const TASK_DRAFT_PREFIX = 'task_editor_draft_edit_v1_';
const TASK_RECOVERY_PREFIX = 'task_editor_draft_recovery_v1_';
const TASK_RECOVERY_PROGRESS_PREFIX = 'task_editor_draft_recovery_progress_v1_';
const PROTECTED_DRAFT_MESSAGE = 'A task draft from another or unverifiable profile was protected. Compare, recover it as a new task, or discard it.';
const states = new Map();

function clone(value) {
  return value == null ? value : structuredClone(value);
}

function same(a, b) {
  return JSON.stringify(a) === JSON.stringify(b);
}

function workingFromSnapshot(snapshot) {
  return {
    model: clone(snapshot.model),
    checkboxes: clone(snapshot.checkboxes || []),
    links: clone(snapshot.links || []),
  };
}

function draftKey(uuid) {
  return TASK_DRAFT_PREFIX + uuid;
}

function recoveryPrefix(uuid) {
  return TASK_RECOVERY_PREFIX + uuid + '_';
}

function recoveryProgressKey(uuid) {
  return TASK_RECOVERY_PROGRESS_PREFIX + uuid;
}

function readRecoveryProgress(uuid) {
  try {
    const value = JSON.parse(localStorage.getItem(recoveryProgressKey(uuid)) || 'null');
    if (!value || value.version !== 1 || !Number.isFinite(Number(value.targetId))
      || Number(value.targetId) <= 0 || !value.targetUuid) return null;
    return value;
  } catch {
    return null;
  }
}

function storeRecoveryProgress(entry, progress) {
  entry.recoveryProgress = progress;
  const raw = JSON.stringify(progress);
  try {
    localStorage.setItem(recoveryProgressKey(entry.uuid), raw);
    if (localStorage.getItem(recoveryProgressKey(entry.uuid)) !== raw) {
      throw new Error('Recovery progress could not be verified');
    }
  } catch (error) {
    throw new Error('Recovery target was created, but its retry state could not be stored: ' + errorMessage(error));
  }
}

function clearRecoveryProgress(entry) {
  try { localStorage.removeItem(recoveryProgressKey(entry.uuid)); } catch {}
  entry.recoveryProgress = null;
}

function recoveryTargetWitness(snapshot) {
  const baseline = baselineFromSnapshot(snapshot);
  return {
    baseline: draftEnvelope(null, baseline).baseline,
    originalSnapshot: clone(snapshot),
  };
}

function recoveryTargetBaseline(progress) {
  let baseline;
  try {
    baseline = baselineFromDraft(progress?.targetWitness, 'task');
  } catch {
    throw new Error('The retained recovery target has no verifiable original snapshot');
  }
  if (Number(baseline.id) !== Number(progress.targetId) || baseline.uuid !== progress.targetUuid) {
    throw new Error('The retained recovery target no longer matches its saved identity');
  }
  return baseline;
}

function findRecoveryKey(uuid) {
  try {
    const prefix = recoveryPrefix(uuid);
    return Object.keys(localStorage).find(key => key.startsWith(prefix) && readDraft(key)) || null;
  } catch {
    return null;
  }
}

function readDraft(key) {
  try {
    const value = JSON.parse(localStorage.getItem(key) || 'null');
    return value?.snapshot ? value : null;
  } catch {
    return null;
  }
}

function archiveUnsafeDraft(key, uuid) {
  try {
    const raw = localStorage.getItem(key);
    if (raw == null) return null;
    const token = globalThis.crypto?.randomUUID?.()
      || `${Date.now()}_${Math.random().toString(36).slice(2)}`;
    const recoveryKey = recoveryPrefix(uuid) + token;
    localStorage.setItem(recoveryKey, raw);
    if (localStorage.getItem(recoveryKey) !== raw) return null;
    localStorage.removeItem(key);
    return recoveryKey;
  } catch {
    return null;
  }
}

function itemById(items, id) {
  return items.find(item => Number(item.id) === Number(id));
}

function keyParts(key) {
  const [area, rawId, field] = String(key).split('.');
  return { area, id: rawId == null ? null : Number(rawId), field: field || rawId };
}

function getValue(working, key) {
  const { area, id, field } = keyParts(key);
  if (area === 'model') return clone(working.model?.[field]);
  const items = area === 'checkbox' ? working.checkboxes : working.links;
  return clone(itemById(items || [], id)?.[field]);
}

function setValue(working, key, value) {
  const { area, id, field } = keyParts(key);
  if (area === 'model') {
    if (working.model) working.model[field] = clone(value);
    return;
  }
  const items = area === 'checkbox' ? working.checkboxes : working.links;
  const item = itemById(items || [], id);
  if (item) item[field] = clone(value);
}

function deriveDirtyKeys(working, snapshot) {
  const dirty = new Set();
  const original = workingFromSnapshot(snapshot);
  const modelFields = new Set([
    ...Object.keys(original.model || {}),
    ...Object.keys(working.model || {}),
  ]);
  for (const field of modelFields) {
    if (!same(working.model?.[field], original.model?.[field])) dirty.add(`model.${field}`);
  }
  for (const area of ['checkbox', 'link']) {
    const current = area === 'checkbox' ? working.checkboxes : working.links;
    const before = area === 'checkbox' ? original.checkboxes : original.links;
    const ids = new Set([...(current || []).map(item => Number(item.id)), ...(before || []).map(item => Number(item.id))]);
    for (const id of ids) {
      const currentItem = itemById(current || [], id);
      const beforeItem = itemById(before || [], id);
      if (!currentItem || !beforeItem) {
        dirty.add(`${area}.${id}.__item`);
        continue;
      }
      for (const field of new Set([...Object.keys(currentItem), ...Object.keys(beforeItem)])) {
        if (!same(currentItem[field], beforeItem[field])) dirty.add(`${area}.${id}.${field}`);
      }
    }
  }
  return dirty;
}

function persist(entry) {
  if (!entry?.baseline?.uuid) return;
  const key = draftKey(entry.baseline.uuid);
  try {
    if (entry.dirtyKeys.size === 0) {
      localStorage.removeItem(key);
      return;
    }
    localStorage.setItem(key, JSON.stringify({
      updatedAt: new Date().toISOString(),
      ...draftEnvelope(clone(entry.working), entry.baseline),
    }));
  } catch {}
}

function makeEntry(snapshot) {
  const baseline = baselineFromSnapshot(snapshot);
  const entry = {
    id: Number(snapshot.model.id),
    uuid: baseline.uuid,
    baseline,
    working: workingFromSnapshot(snapshot),
    dirtyKeys: new Set(),
    issue: '',
    queue: Promise.resolve(),
    pendingCount: 0,
    generation: 1,
    unsafeDraftKey: findRecoveryKey(baseline.uuid),
    editingBlocked: false,
  };
  const key = draftKey(entry.uuid);
  const draft = readDraft(key);
  if (!draft) {
    if (entry.unsafeDraftKey) entry.issue = PROTECTED_DRAFT_MESSAGE;
    return entry;
  }

  if (draftMatchesIdentity(draft, baseline)) {
    try {
      const original = baselineFromDraft(draft, 'task');
      const working = clone(draft.snapshot);
      if (!working?.model || !Array.isArray(working.checkboxes) || !Array.isArray(working.links)) {
        throw new Error('Saved task draft is incomplete');
      }
      entry.baseline = original;
      entry.working = working;
      entry.dirtyKeys = deriveDirtyKeys(working, original.snapshot);
      if (entry.dirtyKeys.size) {
        const restored = original.revision === baseline.revision
          ? 'Unsaved task draft restored.'
          : 'This task draft is based on an older revision. Saving will check its original version.';
        entry.issue = entry.unsafeDraftKey ? `${restored} ${PROTECTED_DRAFT_MESSAGE}` : restored;
      } else if (entry.unsafeDraftKey) {
        entry.issue = PROTECTED_DRAFT_MESSAGE;
      }
      return entry;
    } catch {}
  }

  const archived = archiveUnsafeDraft(key, entry.uuid);
  if (archived) {
    entry.unsafeDraftKey = archived;
    entry.issue = PROTECTED_DRAFT_MESSAGE;
  } else {
    entry.unsafeDraftKey = key;
    entry.editingBlocked = true;
    entry.issue = 'A task draft could not be verified or safely archived. Editing is blocked until it is recovered.';
  }
  return entry;
}

export async function loadTaskAggregate(model, { force = false } = {}) {
  const id = Number(model?.id);
  const existing = states.get(id);
  if (existing && (existing.dirtyKeys.size || existing.pendingCount)) return existing;
  if (existing && !force) return existing;
  const staged = await stageTaskAggregate(model);
  return applyStagedTaskAggregate(staged) || states.get(id);
}

// Reading is not adoption: the event refresh must be able to replace the
// corresponding live controls synchronously with a baseline change.
export async function stageTaskAggregate(model) {
  const id = Number(model?.id);
  const entry = states.get(id);
  const generation = entry?.generation;
  const snapshot = requireSnapshot('task', await call('get_content_snapshot', { kind: 'task', id }));
  return { id, entry, generation, snapshot };
}

export function applyStagedTaskAggregate({ id, entry, generation, snapshot }) {
  const current = states.get(id);
  if (current !== entry || current?.generation !== generation) return null;
  if (current) {
    if (current.dirtyKeys.size || current.pendingCount) return null;
    if (current.baseline.revision !== snapshot.record.revision || current.baseline.profileId !== snapshot.profile_id) {
      adoptSnapshot(current, snapshot, [], new Map());
    }
    return current;
  }
  const created = makeEntry(snapshot);
  states.set(id, created);
  return created;
}

export function taskFieldAlreadySaved(taskId, field, value) {
  const entry = states.get(Number(taskId));
  return entry && !entry.dirtyKeys.has(`model.${field}`) &&
    same(entry.baseline.snapshot.model[field], value);
}

function notifyTaskSettled(entry) {
  if (!entry.pendingCount && !entry.dirtyKeys.size) {
    window.dispatchEvent(new Event('tasks:editing-settled'));
  }
}

export function registerCreatedTask(result) {
  const snapshot = committedSnapshot(result, 'task', result?.id ?? null);
  const entry = makeEntry(snapshot);
  states.set(Number(entry.id), entry);
  return entry;
}

export function taskEntry(taskId) {
  return states.get(Number(taskId)) || null;
}

export function taskModel(taskId, fallback = null) {
  return taskEntry(taskId)?.working?.model || fallback;
}

export function taskCheckboxes(taskId) {
  return taskEntry(taskId)?.working?.checkboxes || [];
}

export function taskLinks(taskId) {
  return taskEntry(taskId)?.working?.links || [];
}

export function taskBaseline(taskId) {
  return taskEntry(taskId)?.baseline || null;
}

export function taskExpectedRevision(taskId) {
  return expectedRevision(taskBaseline(taskId));
}

export function taskIsDirty(taskId) {
  return !!taskEntry(taskId)?.dirtyKeys?.size;
}

export function taskEditingBlocked(taskId) {
  return !!taskEntry(taskId)?.editingBlocked;
}

export function anyTaskDirty() {
  return Array.from(states.values()).some(entry => entry.dirtyKeys.size > 0 || entry.pendingCount > 0);
}

export function taskIssue(taskId) {
  return taskEntry(taskId)?.issue || '';
}

export function markTaskIssue(taskId, message) {
  const entry = taskEntry(taskId);
  if (!entry) return;
  entry.issue = String(message || '');
  const card = document.querySelector(`.task-card[data-task-id="${Number(taskId)}"]`);
  let issue = card?.querySelector('.task-editor-conflict');
  if (!issue && card && entry.issue) {
    issue = document.createElement('div');
    issue.className = 'task-editor-conflict';
    card.insertBefore(issue, card.querySelector('.task-card-body, .task-editor-body'));
  }
  if (issue) {
    issue.textContent = entry.issue;
    issue.style.display = entry.issue ? '' : 'none';
  }
}

export function markAllDirtyTaskIssues(message) {
  for (const entry of states.values()) {
    if (entry.dirtyKeys.size || entry.pendingCount) markTaskIssue(entry.id, message);
  }
}

export function markTaskField(taskId, field, value) {
  const entry = taskEntry(taskId);
  if (!entry) return;
  entry.working.model[field] = value;
  entry.dirtyKeys.add(`model.${field}`);
  persist(entry);
}

export function markCheckboxField(taskId, checkboxId, field, value) {
  const entry = taskEntry(taskId);
  const item = itemById(entry?.working?.checkboxes || [], checkboxId);
  if (!entry || !item) return;
  item[field] = value;
  entry.dirtyKeys.add(`checkbox.${Number(checkboxId)}.${field}`);
  persist(entry);
}

export function markLinkField(taskId, linkId, field, value) {
  const entry = taskEntry(taskId);
  const item = itemById(entry?.working?.links || [], linkId);
  if (!entry || !item) return;
  item[field] = value;
  entry.dirtyKeys.add(`link.${Number(linkId)}.${field}`);
  persist(entry);
}

export function checkboxRemovalKeys(taskId, checkboxId) {
  const entry = taskEntry(taskId);
  const removed = new Set([Number(checkboxId)]);
  let previousSize = -1;
  while (previousSize !== removed.size) {
    previousSize = removed.size;
    for (const item of entry?.working?.checkboxes || []) {
      if (removed.has(Number(item.parent_id))) removed.add(Number(item.id));
    }
  }
  return Array.from(removed, id => `checkbox.${id}.__item`);
}

function adoptSnapshot(entry, snapshot, committedKeys, sentValues) {
  const committedWorking = workingFromSnapshot(snapshot);
  // Successful structural deletion is authoritative for the removed rows.
  // Clear only the explicitly committed row identities; unrelated dirty
  // fields and failed deletions retain their overlays.
  for (const key of committedKeys) {
    const { area, id, field } = keyParts(key);
    if (field !== '__item' || (area !== 'checkbox' && area !== 'link')) continue;
    const items = area === 'checkbox' ? committedWorking.checkboxes : committedWorking.links;
    if (itemById(items || [], id)) continue;
    for (const dirtyKey of Array.from(entry.dirtyKeys)) {
      const dirty = keyParts(dirtyKey);
      if (dirty.area === area && Number(dirty.id) === Number(id)) entry.dirtyKeys.delete(dirtyKey);
    }
  }
  const overlays = new Map();
  for (const key of entry.dirtyKeys) overlays.set(key, getValue(entry.working, key));
  for (const key of committedKeys) {
    if (entry.dirtyKeys.has(key) && same(getValue(entry.working, key), sentValues.get(key))) {
      entry.dirtyKeys.delete(key);
      overlays.delete(key);
    }
  }
  entry.baseline = baselineFromSnapshot(snapshot);
  entry.uuid = entry.baseline.uuid;
  entry.working = committedWorking;
  for (const [key, value] of overlays) setValue(entry.working, key, value);
  entry.generation += 1;
  entry.issue = entry.dirtyKeys.size ? 'Unsaved task changes remain after the last successful update.' : '';
  persist(entry);
  markTaskIssue(entry.id, entry.issue);
}

export function acceptCommittedTaskSnapshot(snapshot, committedKeys = [], sentValues = new Map()) {
  const checked = requireSnapshot('task', snapshot);
  const id = Number(checked.model.id);
  let entry = taskEntry(id);
  if (!entry) {
    entry = makeEntry(checked);
    states.set(id, entry);
    return entry;
  }
  adoptSnapshot(entry, checked, committedKeys, sentValues);
  return entry;
}

export async function mutateTaskAggregate(taskId, command, buildArgs, committedKeys = []) {
  const entry = taskEntry(taskId);
  if (!entry) throw new Error('Task editor has no atomic snapshot');
  entry.pendingCount += 1;
  const run = async () => {
    if (states.get(Number(taskId)) !== entry) {
      throw new Error('Task editor context changed before the queued update could run');
    }
    const sentValues = new Map(committedKeys.map(key => [key, getValue(entry.working, key)]));
    const args = buildArgs(entry, clone(entry.working));
    try {
      const result = await call(command, {
        ...args,
        expectedRevision: expectedRevision(entry.baseline),
      });
      const snapshot = committedSnapshot(result, 'task', entry.id);
      if (states.get(Number(taskId)) !== entry) {
        throw new Error('Task editor context changed while the update was pending');
      }
      adoptSnapshot(entry, snapshot, committedKeys, sentValues);
      return { result, snapshot, entry };
    } catch (error) {
      if (states.get(Number(taskId)) === entry) {
        entry.issue = errorMessage(error);
        persist(entry);
        markTaskIssue(entry.id, entry.issue);
      }
      throw error;
    }
  };
  const pending = entry.queue.then(run, run).finally(() => {
    entry.pendingCount = Math.max(0, entry.pendingCount - 1);
    notifyTaskSettled(entry);
  });
  entry.queue = pending.catch(() => {});
  return pending;
}

export async function reorderTaskAggregates(taskIds) {
  const ids = Array.from(new Set((taskIds || []).map(Number)));
  const entries = ids.map(id => taskEntry(id));
  if (entries.some(entry => !entry)) throw new Error('Task reorder has no atomic snapshot');

  for (const entry of entries) entry.pendingCount += 1;
  const previousQueues = entries.map(entry => entry.queue);
  const run = async () => {
    if (entries.some(entry => states.get(entry.id) !== entry)) {
      throw new Error('Task editor context changed before the queued reorder could run');
    }
    const result = await call('reorder_tasks', {
      ids,
      expectedRevisions: expectedRevisions(entries.map(entry => entry.baseline)),
    });
    if (entries.some(entry => states.get(entry.id) !== entry)) {
      throw new Error('Task editor context changed while the reorder was pending');
    }
    const snapshots = entries.map(entry => committedSnapshot(result, 'task', entry.id));
    entries.forEach((entry, index) => adoptSnapshot(entry, snapshots[index], [], new Map()));
    return { result, entries };
  };
  const operation = Promise.all(previousQueues.map(queue => queue.catch(() => {}))).then(run);
  const pending = operation.finally(() => {
    for (const entry of entries) entry.pendingCount = Math.max(0, entry.pendingCount - 1);
  });
  const queued = pending.catch(() => {});
  for (const entry of entries) entry.queue = queued;
  return pending;
}

export async function discardTaskDraft(taskId) {
  const entry = taskEntry(taskId);
  if (!entry) return;
  await entry.queue;
  try { localStorage.removeItem(draftKey(entry.uuid)); } catch {}
  entry.dirtyKeys.clear();
  entry.working = workingFromSnapshot(entry.baseline.snapshot);
  entry.issue = entry.unsafeDraftKey ? PROTECTED_DRAFT_MESSAGE : '';
  markTaskIssue(entry.id, entry.issue);
  notifyTaskSettled(entry);
}

export function taskUnsafeDraft(taskId) {
  const entry = taskEntry(taskId);
  if (!entry?.unsafeDraftKey) return null;
  return { key: entry.unsafeDraftKey, draft: readDraft(entry.unsafeDraftKey) };
}

export function taskRecoveryProgress(taskId) {
  const entry = taskEntry(taskId);
  if (!entry) return null;
  if (entry.recoveryProgress) return entry.recoveryProgress;
  const progress = readRecoveryProgress(entry.uuid);
  if (!progress || (progress.sourceKey && progress.sourceKey !== entry.unsafeDraftKey)) return null;
  entry.recoveryProgress = progress;
  return progress;
}

export function discardUnsafeTaskDraft(taskId) {
  const entry = taskEntry(taskId);
  if (!entry?.unsafeDraftKey) return false;
  try { localStorage.removeItem(entry.unsafeDraftKey); } catch { return false; }
  entry.unsafeDraftKey = null;
  entry.editingBlocked = false;
  entry.issue = entry.dirtyKeys.size ? 'Unsaved task draft remains.' : '';
  markTaskIssue(entry.id, entry.issue);
  return true;
}

async function mutateRecoveryTarget(sourceEntry, progress, command, args, advanceProgress) {
  const baseline = recoveryTargetBaseline(progress);
  const current = taskEntry(progress.targetId);
  const target = current?.uuid === progress.targetUuid ? current : null;
  const run = async () => {
    const result = await call(command, {
      ...args,
      expectedRevision: expectedRevision(baseline),
    });
    const snapshot = committedSnapshot(result, 'task', progress.targetId);
    progress.targetWitness = recoveryTargetWitness(snapshot);
    advanceProgress?.(progress, result);
    // Persist the new witness and logical step together. A later recovery
    // operation may only advance from this successful committed snapshot.
    storeRecoveryProgress(sourceEntry, progress);
    if (target && states.get(target.id) === target) {
      adoptSnapshot(target, snapshot, [], new Map());
    }
    return { result, snapshot };
  };
  if (!target) return run();
  target.pendingCount += 1;
  const pending = target.queue.then(run, run).finally(() => {
    target.pendingCount = Math.max(0, target.pendingCount - 1);
  });
  target.queue = pending.catch(() => {});
  return pending;
}

export async function discardPartialTaskRecovery(taskId) {
  const sourceEntry = taskEntry(taskId);
  const progress = taskRecoveryProgress(taskId);
  if (!sourceEntry || !progress) return false;
  const baseline = recoveryTargetBaseline(progress);
  const current = taskEntry(progress.targetId);
  const target = current?.uuid === progress.targetUuid ? current : null;
  const run = async () => {
    await call('delete_task', {
      id: progress.targetId,
      expectedRevision: expectedRevision(baseline),
    });
    try { localStorage.removeItem(draftKey(progress.targetUuid)); } catch {}
    if (target && states.get(target.id) === target) states.delete(target.id);
    clearRecoveryProgress(sourceEntry);
    sourceEntry.issue = PROTECTED_DRAFT_MESSAGE;
    markTaskIssue(sourceEntry.id, sourceEntry.issue);
    return true;
  };
  if (!target) return run();
  target.pendingCount += 1;
  const pending = target.queue.then(run, run).finally(() => {
    target.pendingCount = Math.max(0, target.pendingCount - 1);
  });
  target.queue = pending.catch(() => {});
  return pending;
}

export async function recoverUnsafeTaskDraftAsCopy(taskId) {
  const sourceEntry = taskEntry(taskId);
  const source = taskUnsafeDraft(taskId);
  const working = source?.draft?.snapshot;
  if (!sourceEntry || !working?.model) throw new Error('Protected task draft is unavailable');

  let progress = taskRecoveryProgress(taskId);
  let target = null;
  try {
    if (!progress) {
      const created = await call('create_task', {
        title: String(working.model.title || 'Recovered task'),
        categoryId: working.model.category_id ?? null,
        statusId: working.model.status_id ?? null,
      });
      target = registerCreatedTask(created);
      progress = {
        version: 1,
        sourceKey: source.key,
        targetId: target.id,
        targetUuid: target.uuid,
        targetWitness: recoveryTargetWitness(target.baseline.snapshot),
        modelDone: false,
        checkboxes: {},
        links: {},
      };
      storeRecoveryProgress(sourceEntry, progress);
    } else {
      const baseline = recoveryTargetBaseline(progress);
      target = taskEntry(progress.targetId);
      if (target?.uuid !== progress.targetUuid) target = null;
      if (!target) target = { id: baseline.id, uuid: baseline.uuid, baseline };
    }

    if (!progress.modelDone) {
      await mutateRecoveryTarget(sourceEntry, progress, 'update_task', {
        id: target.id,
        title: String(working.model.title || ''),
        categoryId: working.model.category_id ?? null,
        statusId: working.model.status_id ?? null,
        isPinned: !!working.model.is_pinned,
        bgColor: working.model.bg_color ?? null,
        trackerUrl: working.model.tracker_url ?? null,
        notesMd: String(working.model.notes_md || ''),
      }, saved => { saved.modelDone = true; });
    }

    const remaining = [...(working.checkboxes || [])];
    while (remaining.length) {
      const index = remaining.findIndex(item => (
        item.parent_id == null || progress.checkboxes[String(Number(item.parent_id))]?.targetId != null
      ));
      if (index < 0) throw new Error('Protected checklist hierarchy is invalid');
      const [item] = remaining.splice(index, 1);
      const sourceId = String(Number(item.id));
      let copied = progress.checkboxes[sourceId];
      if (!copied) {
        await mutateRecoveryTarget(sourceEntry, progress, 'create_task_checkbox', {
          taskId: target.id,
          parentId: item.parent_id == null
            ? null
            : progress.checkboxes[String(Number(item.parent_id))].targetId,
          text: String(item.text || ''),
        }, (saved, result) => {
          saved.checkboxes[sourceId] = {
            targetId: Number(result.id),
            checkedDone: !item.is_checked,
          };
        });
        copied = progress.checkboxes[sourceId];
      }
      if (item.is_checked && !copied.checkedDone) {
        await mutateRecoveryTarget(sourceEntry, progress, 'update_task_checkbox', {
          id: copied.targetId,
          text: String(item.text || ''),
          isChecked: true,
        }, () => { copied.checkedDone = true; });
      }
    }

    for (const link of working.links || []) {
      const sourceId = String(Number(link.id));
      if (progress.links[sourceId]) continue;
      await mutateRecoveryTarget(sourceEntry, progress, 'create_task_link', {
        taskId: target.id,
        url: String(link.url || ''),
        label: link.label ?? null,
      }, (saved, result) => {
        saved.links[sourceId] = { targetId: Number(result.id) };
      });
    }

    clearRecoveryProgress(sourceEntry);
    discardUnsafeTaskDraft(taskId);
    return target;
  } catch (error) {
    if (progress?.targetId) {
      sourceEntry.issue = `Recovery partially completed in retained task ${progress.targetUuid}. Retry continues that copy; discard removes it.`;
      markTaskIssue(sourceEntry.id, sourceEntry.issue);
      const partial = new Error(`Partial recovery retained task ${progress.targetUuid}: ${errorMessage(error)}`);
      partial.partialOutcome = clone(progress);
      throw partial;
    }
    throw error;
  }
}
