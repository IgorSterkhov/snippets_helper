// Only the main/module shell installs native listeners. The protected journal
// runs on a separate origin with no event plugin capability.
const KINDS = new Set(['note', 'snippet', 'task', 'checkbox', 'task_link']);
const FINAL = new Set(['completed', 'paused', 'failed']);

export function installAgentEvents({ refreshUnread } = {}) {
  const listen = window.__TAURI__?.event?.listen;
  const removers = [];
  const recent = new Set();
  const targets = new Map();
  let closed = false, timer = null, syncPass = false, newContent = false;

  function remember(key) {
    if (recent.has(key)) return false;
    recent.add(key);
    if (recent.size > 256) recent.delete(recent.values().next().value);
    return true;
  }

  function flush() {
    timer = null;
    const detail = { targets: [...targets.values()], agentSync: syncPass };
    const unreadChanged = newContent;
    targets.clear();
    syncPass = newContent = false;
    if (detail.targets.length || detail.agentSync) {
      window.dispatchEvent(new CustomEvent('agent:content-changed', { detail }));
    }
    if (unreadChanged) refreshUnread?.();
  }

  function queue() {
    if (timer == null) timer = setTimeout(flush, 45);
  }

  function subscribe(name, callback) {
    if (typeof listen !== 'function') return;
    listen(name, ({payload}) => { if (!closed) callback(payload); }).then(remove => {
      if (closed) remove();
      else removers.push(remove);
    }).catch(() => {});
  }

  subscribe('agent:content-changed', payload => {
    if (typeof payload?.operation_id !== 'string' || !Array.isArray(payload.targets) ||
        !remember(`commit:${payload.operation_id}`)) return;
    for (const {kind, uuid} of payload.targets) {
      if (KINDS.has(kind) && typeof uuid === 'string') targets.set(`${kind}:${uuid}`, {kind, uuid});
    }
    newContent = true;
    queue();
  });
  subscribe('agent:sync-state', payload => {
    if (typeof payload?.operation_id !== 'string' || !FINAL.has(payload.status) ||
        !remember(`sync:${payload.operation_id}`)) return;
    // An ordinary coordinator pass can also pull unrelated records. Refresh
    // the modules through their guarded paths, not only the original targets.
    syncPass = true;
    queue();
  });
  subscribe('agent:sync-pull-applied', () => {
    // Pending journal work is unchanged, but committed pull data is already
    // visible in SQLite. Use the same dirty-editor guards as a terminal pass.
    syncPass = true;
    queue();
  });

  if (refreshUnread) {
    window.addEventListener('focus', refreshUnread);
    refreshUnread();
  }
  window.addEventListener('pagehide', () => {
    closed = true;
    clearTimeout(timer);
    removers.forEach(remove => remove());
    if (refreshUnread) window.removeEventListener('focus', refreshUnread);
  }, { once: true });
}
