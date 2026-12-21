import { call } from './tauri-api.js';

// Single flight per editor session. Coalesce only events that arrived during
// an in-flight read; always read again after adopting (or failing) that read.
export async function queueContentRefresh(queue, refresh) {
  queue.next = refresh;
  if (queue.running) return;
  queue.running = true;
  try {
    while (queue.next) {
      const next = queue.next;
      queue.next = null;
      await next();
    }
  } finally {
    queue.running = false;
  }
}

// A baseline always comes from one native snapshot read or a committed snapshot.
// List models are intentionally never accepted as a source of a revision.
export async function readContentSnapshot(kind, model) {
  const id = model?.id;
  const uuid = model?.uuid;
  if (id == null && !uuid) throw new Error('Cannot open content without an ID or UUID');
  const snapshot = await call('get_content_snapshot', id != null ? { kind, id } : { kind, uuid });
  return requireSnapshot(kind, snapshot);
}

export function requireSnapshot(kind, snapshot) {
  const record = snapshot?.record;
  if (!record?.target?.uuid || !record?.revision || record.target.kind !== kind || !snapshot?.model || !snapshot?.profile_id) {
    throw new Error('Native content snapshot is incomplete');
  }
  return snapshot;
}

export function baselineFromSnapshot(snapshot) {
  const checked = requireSnapshot(snapshot.record.target.kind, snapshot);
  return {
    kind: checked.record.target.kind,
    id: checked.model.id,
    uuid: checked.record.target.uuid,
    revision: checked.record.revision,
    profileId: checked.profile_id,
    snapshot: checked,
  };
}

export function baselineFromDraft(draft, kind) {
  const saved = draft?.baseline;
  const original = requireSnapshot(kind, draft?.originalSnapshot);
  if (
    !saved
    || saved.kind !== kind
    || saved.uuid !== original.record.target.uuid
    || saved.profileId !== original.profile_id
    || saved.revision !== original.record.revision
    || Number(saved.id) !== Number(original.model.id)
  ) {
    throw new Error('Saved draft has no verifiable original content snapshot');
  }
  return baselineFromSnapshot(original);
}

export function expectedRevision(baseline) {
  if (!baseline?.revision) throw new Error('Content editor has no original revision');
  return baseline.revision;
}

export function expectedRevisions(baselines) {
  return baselines.map(baseline => ({ id: baseline.id, revision: expectedRevision(baseline) }));
}

export function committedSnapshot(result, kind, id = null) {
  const snapshots = result?.snapshots || [];
  const found = snapshots.find(snapshot => (
    snapshot?.record?.target?.kind === kind
    && (id == null || Number(snapshot?.model?.id) === Number(id))
  ));
  if (!found) throw new Error('Native write did not return its committed content snapshot');
  return requireSnapshot(kind, found);
}

export function draftEnvelope(snapshot, base) {
  return {
    snapshot,
    baseline: base ? {
      kind: base.kind,
      id: base.id,
      uuid: base.uuid,
      revision: base.revision,
      profileId: base.profileId,
    } : null,
    // Preserve the complete original paired native snapshot for explicit
    // compare/rebase UI; do not manufacture one for unsaved new records.
    originalSnapshot: base?.snapshot || null,
  };
}

export function draftMatchesBaseline(draft, baseline) {
  const saved = draft?.baseline;
  return !!(
    saved && baseline
    && saved.kind === baseline.kind
    && saved.uuid === baseline.uuid
    && saved.profileId === baseline.profileId
    && saved.revision === baseline.revision
  );
}

export function draftMatchesIdentity(draft, baseline) {
  const saved = draft?.baseline;
  return !!(saved && baseline && saved.kind === baseline.kind && saved.uuid === baseline.uuid && saved.profileId === baseline.profileId);
}

export function errorMessage(error) {
  return String(error?.message || error || 'Unknown content error');
}

export function isContentConflict(error) {
  return error?.code === 'conflict' || /record changed|original revision/i.test(errorMessage(error));
}
