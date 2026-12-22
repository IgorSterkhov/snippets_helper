import { createHistory } from './history.js';

const MODULES = ['notes', 'tasks', 'snippets'];
const SETUP_HEADER = '[mcp_servers.keyboard_helper]';
const QA_SETUP_HEADER = '[mcp_servers.keyboard_helper_qa]';
const TOKEN_ENV = 'KEYBOARD_HELPER_MCP_TOKEN';
const SETUP_ENV_VARS = 'env_vars = ["KEYBOARD_HELPER_MCP_TOKEN"]';
// Windows path and pipe are positional data, never part of this script.
const WSL_LAUNCHER = 'helper=$(/usr/bin/wslpath -u "$1") || exit 1; ' +
  'case "$helper" in /*) exec "$helper" --endpoint "$2";; *) exit 1;; esac';
const WSL_PROMPT = "(set +x; read -r -s -p 'MCP credential: ' KEYBOARD_HELPER_MCP_TOKEN " +
  "&& printf '\\n' && export KEYBOARD_HELPER_MCP_TOKEN && codex)";
const COPY = {
  en: {
    title: 'Local MCP', readOnly: 'READ ONLY', intro: 'Connect Codex to selected Keyboard Helper data on this device. Keep the app running; it can stay in the tray.',
    writeAccess: 'READ + WRITE', noAccess: 'NO ACTIVE ACCESS', history: 'Activity journal',
    issueWrite: 'Issue trusted write key', replaceWrite: 'Replace with trusted write key',
    replaceRead: 'Replace with read-only key', trusted: 'Trusted changes',
    writeIntro: 'A trusted key lets Codex create and edit in the saved scope without asking for each change. You can inspect and undo changes here, not from Codex.',
    writeReview: 'Review the exact saved scope below. Unlisted modules and Notes subfolders are not included.',
    writeEffects: 'Existing shared links can update after sync. Undo cannot take back content someone already saw. Telegra.ph updates remain manual. These permissions do not constrain unrestricted software running as your user.',
    scopeRevokes: 'Saving different permissions revokes the write key. Issue a new key after reviewing the new scope.',
    reviewChanged: 'The saved scope or credential changed. Review the refreshed settings before issuing a write key.',
    writeUnavailable: 'Trusted write access is unavailable in this app instance. Try again in the instance managing MCP.',
    loading: 'Loading connection…', disabled: 'Disabled', needsKey: 'Enabled · credential required',
    unavailable: 'Enabled · endpoint unavailable', ready: 'Enabled · ready', refresh: 'Refresh',
    scope: '1. Data access', notes: 'Notes', tasks: 'Tasks', snippets: 'Snippets', modules: 'Modules',
    folders: 'Allowed Notes folders', exact: 'Only checked folders are shared; subfolders must be selected separately.',
    empty: 'No live Notes folders to select.', noName: 'Unnamed folder',
    limited: 'Only the first 512 selectable folders are shown. Previously allowed live folders are shown first.',
    missing: 'Some saved folders are no longer selectable. Saving updates the selection to the folders shown.',
    enable: 'Enable read access', save: 'Save permissions', disable: 'Disable access',
    credential: '2. Client credential', issue: 'Issue credential', rotate: 'Rotate credential', revoke: 'Revoke credential',
    needEnable: 'Save read permissions and enable access first.',
    oneTime: 'The credential is only available in this window when issued. If lost, rotate it.',
    clipboardWarning: 'Copying can leave the credential in your clipboard history. Keep it private and clear it from clipboard history after use.',
    reveal: 'Reveal new credential', hide: 'Hide credential', copyToken: 'Copy credential',
    setup: '3. Native Codex setup', unavailableSetup: 'The installed helper could not be verified. Use a native install with keyboard-helper-mcp beside the app.',
    noSetup: 'Issue a credential and wait for the local endpoint before copying setup.',
    unsaved: 'Save or revert permission changes before copying setup.',
    toml: 'Add this block to your Codex config.toml (in .codex under your home directory, or in CODEX_HOME if set). Edit an existing keyboard_helper entry instead of adding it twice.',
    copySetup: 'Copy Codex setup', client: 'Where Codex runs', nativeWindows: 'Native Windows', wsl: 'WSL2 (Linux CLI)',
    windowsSetup: '3. Codex setup',
    wslToml: 'Add this block inside your WSL2 distribution to ~/.codex/config.toml (or $CODEX_HOME/config.toml if set). Replace the existing keyboard_helper entry, if any.',
    wslInterop: 'WSL2 must be able to run Windows executables (interop), and the drive containing Keyboard Helper must be accessible. Leave WSLENV in this MCP entry only.',
    wslUnavailable: 'WSL2 setup is unavailable. It requires the installed Windows helper on a drive and a matching local named pipe.',
    wslEnv: 'In a private Bash session inside WSL2, exit any already-running Codex CLI. Run the command below and enter the key at the hidden prompt. The variable is set only for this launch.',
    privateEnv: 'Pass KEYBOARD_HELPER_MCP_TOKEN only to the process that launches Codex. Do not save it in config.toml, startup files, or global environment settings.',
    windowsEnv: "In a native PowerShell session, run `$env:KEYBOARD_HELPER_MCP_TOKEN = [System.Net.NetworkCredential]::new('', (Read-Host 'MCP credential' -AsSecureString)).Password`. Then start a new native Codex process from that same shell so it inherits the variable (exit any already-running instance). After Codex exits, run `Remove-Item Env:KEYBOARD_HELPER_MCP_TOKEN`.",
    unixEnv: "In a private Bash or Zsh session, run `read -rs KEYBOARD_HELPER_MCP_TOKEN` and enter the credential. Then run `export KEYBOARD_HELPER_MCP_TOKEN` and start a new native Codex process from that shell (exit any already-running instance). After Codex exits, run `unset KEYBOARD_HELPER_MCP_TOKEN`.",
    cancel: 'Cancel', confirmRotate: 'The old credential stops working immediately. You will need to restart Codex with the new credential.',
    confirmRevoke: 'The credential stops working immediately and active connections are closed. Read permissions remain selected.',
    confirmDisable: 'This closes client connections and revokes the credential. Your read selections are kept for review.',
    copied: 'Copied.', manual: 'Automatic copy is unavailable. The text is selected; use your normal Copy shortcut.',
    changed: 'The connection or permission view changed. Review it before copying the setup again.',
    folderChanged: 'Selectable folders changed. Refresh and review read permissions before saving.',
    failed: 'Could not complete the request. Refresh the connection and try again.',
  },
  ru: {
    title: 'Локальный MCP', readOnly: 'ТОЛЬКО ЧТЕНИЕ', intro: 'Подключите Codex к выбранным данным Keyboard Helper на этом устройстве. Приложение должно работать; его можно свернуть в трей.',
    writeAccess: 'ЧТЕНИЕ И ЗАПИСЬ', noAccess: 'НЕТ АКТИВНОГО ДОСТУПА', history: 'Журнал изменений',
    issueWrite: 'Выпустить ключ для правок', replaceWrite: 'Разрешить правки и заменить ключ',
    replaceRead: 'Заменить на ключ только для чтения', trusted: 'Редактирование без подтверждений',
    writeIntro: 'Доверенный ключ разрешает Codex создавать и редактировать записи в сохранённых областях без запроса на каждое изменение. Посмотреть и отменить изменения можно здесь, но не из Codex.',
    writeReview: 'Проверьте точную область доступа ниже. Неуказанные модули и вложенные папки заметок не входят в неё.',
    writeEffects: 'Действующие общие ссылки могут обновиться после синхронизации. Отмена не скроет уже увиденное содержимое. Telegra.ph обновляется вручную. Эти разрешения не ограничивают программы с полным доступом от вашего имени.',
    scopeRevokes: 'Сохранение других разрешений отзовёт ключ с записью. После проверки областей доступа выпустите новый ключ.',
    reviewChanged: 'Сохранённые разрешения или ключ изменились. Проверьте обновлённые настройки перед выпуском ключа с записью.',
    writeUnavailable: 'Доверенная запись недоступна в этом экземпляре. Попробуйте в экземпляре, который управляет MCP.',
    loading: 'Загрузка подключения…', disabled: 'Отключён', needsKey: 'Включён · нужен ключ',
    unavailable: 'Включён · локальный канал недоступен', ready: 'Включён · готов', refresh: 'Обновить',
    scope: '1. Доступ к данным', notes: 'Заметки', tasks: 'Задачи', snippets: 'Сниппеты', modules: 'Модули',
    folders: 'Разрешённые папки заметок', exact: 'Доступны только отмеченные папки. Вложенные папки нужно отмечать отдельно.',
    empty: 'Нет доступных папок заметок.', noName: 'Папка без названия',
    limited: 'Отображаются первые 512 доступных папок. Ранее выбранные действующие папки показаны первыми.',
    missing: 'Некоторые сохранённые папки недоступны. После сохранения останутся только отмеченные папки из списка.',
    enable: 'Включить чтение', save: 'Сохранить разрешения', disable: 'Отключить доступ',
    credential: '2. Ключ клиента', issue: 'Выпустить ключ', rotate: 'Заменить ключ', revoke: 'Отозвать ключ',
    needEnable: 'Сначала выберите разрешения и включите доступ.',
    oneTime: 'Новый ключ доступен в этом окне один раз после выпуска. Если он потерян, выпустите новый.',
    clipboardWarning: 'Копия ключа может остаться в истории буфера обмена. Не передавайте ключ другим и удалите его из истории после использования.',
    reveal: 'Показать новый ключ', hide: 'Скрыть ключ', copyToken: 'Скопировать ключ',
    setup: '3. Настройка нативного Codex', unavailableSetup: 'Не удалось проверить установленный helper. Нужна нативная сборка с keyboard-helper-mcp рядом с приложением.',
    noSetup: 'Выпустите ключ и дождитесь запуска локального канала, чтобы скопировать настройки.',
    unsaved: 'Сохраните или отмените изменения разрешений перед копированием.',
    toml: 'Добавьте блок в config.toml Codex (в папке .codex домашнего каталога или в CODEX_HOME, если он задан). Если запись keyboard_helper уже есть, измените её вместо добавления второй.',
    copySetup: 'Скопировать настройки Codex', client: 'Где запущен Codex', nativeWindows: 'Windows (нативный Codex)', wsl: 'WSL2 (Linux CLI)',
    windowsSetup: '3. Настройка Codex',
    wslToml: 'Добавьте блок в ~/.codex/config.toml внутри дистрибутива WSL2 (или в $CODEX_HOME/config.toml, если задан CODEX_HOME). Если запись keyboard_helper уже есть, замените её.',
    wslInterop: 'В WSL2 должны быть доступны запуск программ Windows (interop) и диск с Keyboard Helper. Оставьте WSLENV только в этой записи MCP.',
    wslUnavailable: 'Настройка WSL2 недоступна: нужны установленный Windows helper на диске и соответствующий локальный именованный канал.',
    wslEnv: 'В отдельной сессии Bash внутри WSL2 завершите ранее запущенный Codex CLI. Выполните команду ниже и введите ключ в скрытом приглашении. Переменная задаётся только для этого запуска.',
    privateEnv: 'Передавайте KEYBOARD_HELPER_MCP_TOKEN только процессу, который запускает Codex. Не сохраняйте ключ в config.toml, файлах запуска или глобальных переменных среды.',
    windowsEnv: "В нативной сессии PowerShell выполните `$env:KEYBOARD_HELPER_MCP_TOKEN = [System.Net.NetworkCredential]::new('', (Read-Host 'Ключ MCP' -AsSecureString)).Password`. Запустите новый нативный процесс Codex из той же сессии, чтобы он унаследовал переменную (завершите уже запущенный экземпляр). После выхода выполните `Remove-Item Env:KEYBOARD_HELPER_MCP_TOKEN`.",
    unixEnv: 'В приватной сессии Bash или Zsh выполните `read -rs KEYBOARD_HELPER_MCP_TOKEN` и введите ключ. Затем выполните `export KEYBOARD_HELPER_MCP_TOKEN` и запустите новый нативный процесс Codex из этой же сессии (завершите уже запущенный экземпляр). После выхода выполните `unset KEYBOARD_HELPER_MCP_TOKEN`.',
    cancel: 'Отмена', confirmRotate: 'Старый ключ немедленно перестанет работать. Нужно будет перезапустить Codex с новым ключом.',
    confirmRevoke: 'Ключ немедленно перестанет работать, активные подключения будут закрыты. Разрешения на чтение сохранятся.',
    confirmDisable: 'Подключения будут закрыты, а ключ отозван. Выбор разрешений сохранится для просмотра.',
    copied: 'Скопировано.', manual: 'Автоматическое копирование недоступно. Текст выделен — скопируйте его обычным сочетанием клавиш.',
    changed: 'Подключение или разрешения изменились. Проверьте их перед повторным копированием настроек.',
    folderChanged: 'Список доступных папок изменился. Обновите окно и проверьте разрешения перед сохранением.',
    failed: 'Не удалось выполнить запрос. Обновите подключение и повторите попытку.',
  },
};

const QA_COPY = {
  en: {
    title: 'Local MCP · QA',
    intro: 'Connect an isolated Codex client to the sample data for this QA session. Every app launch creates a new session. Keep the app running in the tray while you test.',
    writeEffects: 'QA edits stay in this session and do not sync. Undo cannot hide content a client has already seen.',
    confirmRotate: 'The old key stops working immediately. Use the new key only for your isolated QA client.',
    toml: 'Choose a new, empty CODEX_HOME directory for the isolated Windows QA client. Add this block to config.toml in that directory. Leave your regular Codex configuration unchanged.',
    wslToml: 'Inside WSL2, choose a new, empty CODEX_HOME directory for the isolated QA client. Add this block to config.toml in that directory. Leave your regular Codex configuration unchanged.',
    wslInterop: 'WSL2 needs Windows interop and access to the drive holding the QA helper. Keep WSLENV inside this MCP entry.',
    wslEnv: 'In a private Bash session, pass the QA directory as CODEX_HOME and the new key as KEYBOARD_HELPER_MCP_TOKEN only to the separate QA process. Enter the key at a hidden prompt.',
    windowsEnv: 'In a private PowerShell session, pass the QA directory as CODEX_HOME and the new key as KEYBOARD_HELPER_MCP_TOKEN only to the separate QA process. Enter the key at a hidden prompt.',
    unavailableSetup: 'Could not verify the QA helper. Keep keyboard-helper-mcp.exe beside keyboard-helper-qa.exe.',
    wslUnavailable: 'Could not prepare WSL2 setup. Use the matching QA helper on a Windows drive and the QA session’s local named pipe.',
  },
  ru: {
    title: 'Локальный MCP · QA',
    intro: 'Подключите отдельный тестовый Codex к учебным данным этой сессии. Каждый запуск приложения создаёт новую сессию. Во время проверки приложение может оставаться в трее.',
    writeEffects: 'Правки остаются в этой QA-сессии и не синхронизируются. Отмена не скроет данные, которые клиент уже видел.',
    confirmRotate: 'Старый ключ сразу перестанет работать. Используйте новый ключ только в отдельном тестовом клиенте.',
    toml: 'Выберите новый пустой каталог CODEX_HOME для отдельного тестового клиента Windows. Добавьте блок в config.toml в этом каталоге. Рабочую конфигурацию Codex не меняйте.',
    wslToml: 'Внутри WSL2 выберите новый пустой каталог CODEX_HOME для отдельного тестового клиента. Добавьте блок в config.toml в этом каталоге. Рабочую конфигурацию Codex не меняйте.',
    wslInterop: 'В WSL2 должен быть доступен запуск программ Windows (interop) и диск с QA helper. Оставьте WSLENV только в этой записи MCP.',
    wslEnv: 'В приватном сеансе Bash передайте каталог QA через CODEX_HOME и новый ключ через KEYBOARD_HELPER_MCP_TOKEN только отдельному тестовому процессу. Введите ключ в скрытом приглашении.',
    windowsEnv: 'В приватном сеансе PowerShell передайте каталог QA через CODEX_HOME и новый ключ через KEYBOARD_HELPER_MCP_TOKEN только отдельному тестовому процессу. Введите ключ в скрытом приглашении.',
    unavailableSetup: 'Не удалось проверить QA helper. Поместите keyboard-helper-mcp.exe рядом с keyboard-helper-qa.exe.',
    wslUnavailable: 'Не удалось подготовить настройку WSL2. Нужен QA helper на диске Windows и локальный именованный канал этой QA-сессии.',
  },
};

function node(tag, text, className) {
  const result = document.createElement(tag);
  if (text != null) result.textContent = text;
  if (className) result.className = className;
  return result;
}

function testId(element, name) {
  element.dataset.testid = `mcp-${name}`;
  return element;
}

function button(label, id, action, { disabled = false, kind = '' } = {}) {
  const b = testId(node('button', label, kind && `mcp-${kind}`), id);
  b.type = 'button';
  b.disabled = disabled;
  b.addEventListener('click', action);
  return b;
}

function checkbox(label, id, value, checked, changed) {
  const wrapper = node('label');
  const input = testId(node('input'), id);
  input.type = 'checkbox';
  input.value = value;
  input.checked = checked;
  input.addEventListener('change', () => changed(input.checked));
  wrapper.append(input, node('span', label));
  return wrapper;
}

function settingsKey(settings) {
  return JSON.stringify([
    settings.enabled,
    [...settings.modules].sort(),
    [...settings.note_folder_uuids].sort(),
  ]);
}

function selectedFolderKey(view) {
  const byId = new Map(view.folders.map(folder => [folder.uuid, folder]));
  return JSON.stringify([...view.status.note_folder_uuids].sort().map(uuid => {
    const folder = byId.get(uuid);
    return folder ? [uuid, folder.name, folder.parent_name] : [uuid];
  }));
}

function sameConnection(before, fresh) {
  return before.platform === fresh.platform && before.portable_qa === fresh.portable_qa && before.setup === fresh.setup &&
    before.status.has_credential === fresh.status.has_credential &&
    before.status.trusted_writes_enabled === fresh.status.trusted_writes_enabled &&
    before.status.write_review === fresh.status.write_review &&
    before.status.endpoint === fresh.status.endpoint &&
    settingsKey(before.status) === settingsKey(fresh.status) &&
    selectedFolderKey(before) === selectedFolderKey(fresh);
}

function windowsSetupParts({ setup, status, portable_qa }) {
  const { enabled, has_credential, endpoint } = status;
  if (!enabled || !has_credential || typeof setup !== 'string' || typeof endpoint !== 'string' ||
      !/^\\\\\.\\pipe\\keyboard-helper-mcp-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(endpoint)) return null;
  // Only decode the quoted command in setup_for's exact native format.
  // Rebuild that format with the current pipe to reject unsupported fields.
  const expectedHeader = portable_qa === true ? QA_SETUP_HEADER : SETUP_HEADER;
  const [header, command] = setup.split('\n', 2);
  if (header !== expectedHeader || !command?.startsWith('command = ')) return null;
  let helper;
  try {
    helper = JSON.parse(command.slice('command = '.length));
  } catch {
    return null;
  }
  if (typeof helper !== 'string' ||
      !/^[A-Za-z]:[\\/](?:[^<>:"/\\|?*\x00-\x1f\x7f]+[\\/])*keyboard-helper-mcp\.exe$/.test(helper)) return null;
  if (setup !== [
    header,
    `command = ${JSON.stringify(helper)}`,
    `args = ["--endpoint", ${JSON.stringify(endpoint)}]`,
    SETUP_ENV_VARS,
    '',
  ].join('\n')) return null;
  return { header, helper, endpoint };
}

function wslSetup(parts) {
  if (!parts) return null;
  const { header, helper, endpoint } = parts;
  return [
    header,
    'command = "/bin/sh"',
    `args = ${JSON.stringify(['-c', WSL_LAUNCHER, 'keyboard-helper-mcp', helper, endpoint])}`,
    SETUP_ENV_VARS,
    `env = { WSLENV = "${TOKEN_ENV}/w" }`,
    '',
  ].join('\n');
}

export function setupPresentation(current, language, client) {
  const windows = current.platform === 'windows';
  const wsl = windows && client === 'wsl';
  const portable = current.portable_qa === true;
  const t = portable ? { ...COPY[language], ...QA_COPY[language] } : COPY[language];
  const parts = wsl || portable ? windowsSetupParts(current) : null;
  return {
    config: wsl ? wslSetup(parts) : (portable && !parts ? null : current.setup),
    toml: wsl ? t.wslToml : t.toml,
    env: wsl ? t.wslEnv : windows || portable ? t.windowsEnv : t.unixEnv,
    prompt: wsl && !portable ? WSL_PROMPT : null,
  };
}

export function renderAgentSettings(root, invoke) {
  let language = 'en', view = null, draft = null, busy = false, closed = false;
  // This trusted window's identity outlives a failed connection read.
  let client = 'native', historyOpen = false, portableQa = null;
  let token = '', revealed = false, error = '', generation = 0;
  const i18n = () => portableQa === true ? { ...COPY[language], ...QA_COPY[language] } : COPY[language];
  const isWsl = current => current.platform === 'windows' && client === 'wsl';
  const setupText = current => setupPresentation(current, language, client).config;
  const history = createHistory(root, { invoke, language: () => language, node, button, testId, confirm,
    portableQa: () => portableQa === true,
    close: () => {
      historyOpen = false;
      render();
      root.querySelector('[data-testid=mcp-history]')?.focus();
      revalidate();
    },
  });
  root.classList.add('mcp-panel');

  async function readView() {
    return JSON.parse(await invoke('agent_get_settings'));
  }

  function clearToken() {
    token = '';
    revealed = false;
    const input = root.querySelector('[data-testid=mcp-token]');
    if (input) input.value = '';
  }

  function adopt(next) {
    const live = new Set(next.folders.map(folder => folder.uuid));
    draft = {
      enabled: next.status.enabled,
      modules: [...next.status.modules],
      note_folder_uuids: next.status.note_folder_uuids.filter(uuid => live.has(uuid)),
    };
    portableQa ??= next.portable_qa === true;
    language = next.language === 'ru' ? 'ru' : 'en';
    view = next;
    if (next.platform !== 'windows') client = 'native';
    if (root.id === 'mcp-settings') {
      document.documentElement.lang = language;
      document.title = `${i18n().title} · Keyboard Helper`;
    }
  }

  function editSet(field, value, checked) {
    generation++;
    const values = new Set(draft[field]);
    if (checked) values.add(value);
    else values.delete(value);
    draft[field] = [...values];
    render();
  }

  async function perform(command, args, clears = false) {
    if (busy || closed) return;
    const before = view;
    generation++;
    if (clears) clearToken();
    busy = true;
    error = '';
    render();
    try {
      let issued;
      if (command) issued = await invoke(command, args);
      const next = await readView();
      if (!closed) {
        if (before && !sameConnection(before, next)) clearToken();
        adopt(next);
        const writing = command === 'agent_rotate_write_credential';
        if ((writing || command === 'agent_rotate_credential') && next.status.has_credential &&
            (next.status.trusted_writes_enabled === true) === writing &&
            typeof issued === 'string' && /^[0-9a-f]{64}$/.test(issued)) {
          token = issued;
        }
      }
    } catch (reason) {
      clearToken();
      view = null;
      error = reason?.code === 'folder_selection_changed' ? 'folderChanged'
        : reason?.code === 'review_changed' ? 'reviewChanged'
        : command === 'agent_rotate_write_credential' && reason?.code === 'unavailable' ? 'writeUnavailable'
        : 'failed';
      if (error === 'reviewChanged' || error === 'writeUnavailable') {
        try {
          const next = await readView();
          if (!closed) adopt(next);
        } catch { /* Leave the error and a manual refresh. */ }
      }
    } finally {
      busy = false;
      if (!closed) render();
    }
  }

  function confirm(label, message, action) {
    const t = i18n();
    const dialog = node('dialog');
    const actions = node('div', null, 'mcp-actions');
    const cancel = button(t.cancel, 'cancel', () => dialog.close());
    cancel.autofocus = true;
    actions.append(cancel, button(label, 'confirm', () => {
      dialog.close();
      action();
    }, { kind: 'danger' }));
    const heading = node('h2', label);
    heading.id = 'mcp-confirm-title';
    heading.tabIndex = -1;
    dialog.setAttribute('aria-labelledby', heading.id);
    dialog.append(heading, typeof message === 'string' ? node('p', message) : message, actions);
    dialog.addEventListener('close', () => dialog.remove(), { once: true });
    root.append(dialog);
    dialog.showModal();
    if (dialog.scrollHeight > dialog.clientHeight) {
      heading.focus({ preventScroll: true });
      dialog.scrollTop = 0;
    }
  }

  function reviewWrite() {
    const t = i18n();
    const before = view;
    const reviewed = generation;
    const { enabled, modules, note_folder_uuids, write_review, has_credential } = before.status;
    if (!write_review || !enabled) return;
    const message = node('div');
    const scope = node('div', null, 'mcp-review-scope');
    scope.tabIndex = 0;
    scope.append(node('p', modules.map(module => t[module]).join(' · ')));
    if (note_folder_uuids.length) {
      const byId = new Map(before.folders.map(folder => [folder.uuid, folder]));
      const folders = node('ul');
      for (const uuid of note_folder_uuids) {
        const folder = byId.get(uuid);
        if (!folder) return;
        const row = node('li', [folder.parent_name, folder.name || t.noName].filter(Boolean).join(' / '));
        row.append(node('small', uuid));
        folders.append(row);
      }
      scope.append(folders);
    }
    message.append(node('p', t.writeIntro), node('p', t.writeReview), scope, node('p', t.writeEffects));
    if (has_credential) message.append(node('p', t.confirmRotate));
    confirm(has_credential ? t.replaceWrite : t.issueWrite, message, () => {
      if (closed || historyOpen || view !== before || generation !== reviewed) return;
      perform('agent_rotate_write_credential', {
        review: write_review, settings: { enabled, modules, note_folder_uuids },
      }, true);
    });
  }

  function notify(key) {
    const field = root.querySelector('[data-testid=mcp-feedback]');
    if (field) field.textContent = i18n()[key];
  }

  async function copyInput(input) {
    if (!input?.value || closed) return;
    try {
      if (!navigator.clipboard?.writeText) throw new Error('Clipboard unavailable');
      await navigator.clipboard.writeText(input.value);
      if (!closed) notify('copied');
    } catch {
      if (!input.isConnected || !input.value || closed) return;
      input.focus();
      input.select();
      notify('manual');
    }
  }

  async function copySetup() {
    const before = view;
    const reviewed = generation;
    if (closed || busy || !before || !setupText(before) || settingsKey(before.status) !== settingsKey(draft)) return;
    try {
      const fresh = await readView();
      if (closed || busy || view !== before || generation !== reviewed) return;
      if (!sameConnection(before, fresh)) {
        clearToken();
        adopt(fresh);
        error = 'changed';
        render();
        return;
      }
      await copyInput(root.querySelector('[data-testid=mcp-setup]'));
    } catch {
      if (closed || busy || view !== before || generation !== reviewed) return;
      clearToken();
      view = null;
      error = 'failed';
      render();
    }
  }

  function render() {
    if (closed || historyOpen) return;
    const t = i18n();
    const focused = root.contains(document.activeElement) ? document.activeElement : null;
    const scroll = root.querySelector('.mcp-folders')?.scrollTop;
    const status = view?.status;
    const statusLabel = !status ? (busy ? t.loading : '—')
      : !status.enabled ? t.disabled : !status.has_credential ? t.needsKey
      : !status.endpoint ? t.unavailable : t.ready;
    const header = node('header', null, 'mcp-header');
    const state = testId(node('span', statusLabel, 'mcp-badge'), 'status');
    state.setAttribute('role', 'status');
    const writing = status?.trusted_writes_enabled === true;
    const rights = status?.enabled && status.has_credential && status.endpoint
      ? writing ? t.writeAccess : t.readOnly : t.noAccess;
    const links = node('div', null, 'mcp-header');
    links.append(testId(node('span', rights, 'mcp-badge'), 'rights'), button(t.history, 'history', () => {
      if (busy || closed || portableQa === null) return;
      generation++;
      revealed = false;
      const tokenInput = root.querySelector('[data-testid=mcp-token]');
      if (tokenInput) tokenInput.value = '';
      historyOpen = true;
      history.open();
    }, { disabled: busy || portableQa === null, kind: 'primary' }));
    header.append(node('h1', t.title), state);
    root.replaceChildren(header, node('p', t.intro, 'mcp-muted'), links);
    const feedback = testId(node('p', null, 'mcp-muted'), 'feedback');
    feedback.setAttribute('role', 'status');
    const errorLine = testId(node('p', error ? t[error] : null, 'mcp-error'), 'error');
    errorLine.setAttribute('role', 'alert');
    errorLine.hidden = !error;
    root.append(errorLine, feedback);
    if (!status) {
      if (!busy) root.append(button(t.refresh, 'refresh', () => perform()));
      return;
    }

    const pending = { ...draft, note_folder_uuids: draft.modules.includes('notes') ? draft.note_folder_uuids : [] };
    const changed = settingsKey(pending) !== settingsKey(status);
    const hasReadScope = pending.modules.some(module => module !== 'notes' || pending.note_folder_uuids.length);
    const scoped = node('section');
    scoped.append(node('h2', t.scope));
    const modules = node('fieldset', null, 'mcp-modules');
    modules.disabled = busy;
    modules.append(node('legend', t.modules));
    for (const module of MODULES) {
      modules.append(checkbox(t[module], `module-${module}`, module,
        draft.modules.includes(module), checked => editSet('modules', module, checked)));
    }
    scoped.append(modules);

    if (draft.modules.includes('notes')) {
      const folders = node('fieldset');
      folders.disabled = busy;
      folders.append(node('legend', t.folders), node('p', t.exact, 'mcp-muted'));
      if (!view.folders.length) folders.append(node('p', t.empty, 'mcp-muted'));
      else {
        const list = node('div', null, 'mcp-folders');
        const names = view.folders.map(folder =>
          [folder.parent_name, folder.name || t.noName].filter(Boolean).join(' / '));
        const counts = new Map();
        for (const label of names) counts.set(label, (counts.get(label) || 0) + 1);
        view.folders.forEach((folder, index) => {
          let label = names[index];
          if (counts.get(label) > 1) label += ` · ${folder.uuid}`;
          list.append(checkbox(label, 'folder', folder.uuid, draft.note_folder_uuids.includes(folder.uuid),
            checked => editSet('note_folder_uuids', folder.uuid, checked)));
        });
        folders.append(list);
      }
      if (view.folders_truncated) folders.append(node('p', t.limited, 'mcp-muted'));
      scoped.append(folders);
    }
    if (status.note_folder_uuids.some(uuid => !view.folders.some(folder => folder.uuid === uuid))) {
      scoped.append(node('p', t.missing, 'mcp-muted'));
    }

    const scopeActions = node('div', null, 'mcp-actions');
    scopeActions.append(button(status.enabled ? t.save : t.enable, status.enabled ? 'save-scope' : 'enable',
      () => perform('agent_set_settings', { settings: { ...pending, enabled: true } }, writing),
      { disabled: busy || !hasReadScope || (status.enabled && !changed), kind: 'primary' }));
    if (status.enabled) {
      scopeActions.append(button(t.disable, 'disable', () => confirm(t.disable, t.confirmDisable, () =>
        perform('agent_set_settings', { settings: {
          enabled: false, modules: status.modules, note_folder_uuids: status.note_folder_uuids,
        } }, true)), { disabled: busy, kind: 'danger' }));
    }
    scopeActions.append(button(t.refresh, 'refresh', () => perform(undefined, undefined, true), { disabled: busy }));
    if (writing) scoped.append(node('p', t.scopeRevokes, 'mcp-muted'));
    scoped.append(scopeActions);

    const credential = node('section');
    credential.append(node('h2', t.credential), node('p', status.enabled ? t.oneTime : t.needEnable, 'mcp-muted'));
    const keyActions = node('div', null, 'mcp-actions');
    if (status.enabled) {
      const issue = () => perform('agent_rotate_credential', undefined, true);
      const issueLabel = writing ? t.replaceRead : status.has_credential ? t.rotate : t.issue;
      keyActions.append(button(issueLabel, 'issue',
        () => status.has_credential ? confirm(issueLabel, t.confirmRotate, issue) : issue(),
        { disabled: busy || changed, kind: 'primary' }));
      if (status.has_credential) keyActions.append(button(t.revoke, 'revoke', () =>
        confirm(t.revoke, t.confirmRevoke, () => perform('agent_revoke_credential', undefined, true)),
        { disabled: busy, kind: 'danger' }));
    }
    credential.append(keyActions);
    if (token) {
      credential.append(node('p', t.clipboardWarning, 'mcp-muted'));
      keyActions.append(button(revealed ? t.hide : t.reveal, revealed ? 'token-hide' : 'token-reveal',
        () => { revealed = !revealed; render(); }, { disabled: busy }));
      if (revealed) {
        const input = testId(node('input'), 'token');
        input.type = 'text';
        input.readOnly = true;
        input.autocomplete = 'off';
        input.spellcheck = false;
        input.setAttribute('aria-label', t.credential);
        input.value = token;
        keyActions.append(button(t.copyToken, 'copy-token', () => copyInput(input), { disabled: busy }));
        credential.append(input);
      }
    }
    if (status.enabled) {
      const trusted = node('div', null, 'mcp-trusted');
      trusted.append(node('h2', t.trusted), node('p', t.writeIntro, 'mcp-muted'),
        button(status.has_credential ? t.replaceWrite : t.issueWrite, 'issue-write', reviewWrite,
          { disabled: busy || changed || !status.write_review }));
      credential.append(trusted);
    }

    const setup = node('section');
    const windows = view.platform === 'windows';
    const wsl = isWsl(view);
    const setupTitle = windows ? t.windowsSetup : t.setup;
    setup.append(node('h2', setupTitle));
    if (windows) {
      const clients = node('fieldset', null, 'mcp-clients');
      clients.disabled = busy;
      clients.append(node('legend', t.client));
      for (const [value, name] of [['native', t.nativeWindows], ['wsl', t.wsl]]) {
        const label = node('label');
        const input = testId(node('input'), `client-${value}`);
        input.type = 'radio';
        input.name = 'mcp-codex-client';
        input.value = value;
        input.checked = value === client;
        input.addEventListener('change', () => {
          if (!input.checked || value === client) return;
          client = value;
          generation++;
          render();
        });
        label.append(input, node('span', name));
        clients.append(label);
      }
      setup.append(clients);
    }
    if (wsl) setup.append(node('p', t.wslInterop, 'mcp-muted'));
    const presentation = setupPresentation(view, language, client);
    const config = presentation.config;
    if (config && !changed) {
      const input = testId(node('textarea'), 'setup');
      input.readOnly = true;
      input.spellcheck = false;
      input.wrap = 'off';
      input.setAttribute('aria-label', setupTitle);
      input.value = config;
      setup.append(node('p', presentation.toml), input,
        button(t.copySetup, 'copy-setup', copySetup, { disabled: busy, kind: 'primary' }));
    } else {
      setup.append(node('p', !status.enabled ? t.needEnable : changed ? t.unsaved
        : status.endpoint ? (wsl ? t.wslUnavailable : t.unavailableSetup) : t.noSetup, 'mcp-muted'));
    }
    if (status.enabled) {
      setup.append(node('p', t.privateEnv, 'mcp-muted'));
      if (wsl) {
        setup.append(node('p', presentation.env));
        if (presentation.prompt) {
          const prompt = node('p');
          prompt.append(node('code', presentation.prompt));
          setup.append(prompt);
        }
      } else {
        const env = node('p');
        presentation.env.split('`').forEach((part, i) => {
          env.append(i % 2 ? node('code', part) : document.createTextNode(part));
        });
        setup.append(env);
      }
    }
    root.append(scoped, credential, setup);
    if (scroll != null && root.querySelector('.mcp-folders')) root.querySelector('.mcp-folders').scrollTop = scroll;
    if (focused?.dataset.testid) {
      [...root.querySelectorAll('[data-testid]')].find(el =>
        el.dataset.testid === focused.dataset.testid && el.value === focused.value)?.focus({ preventScroll: true });
    }
  }

  function dispose() {
    closed = true;
    history.dispose();
    window.removeEventListener('focus', revalidate);
    clearToken();
    root.replaceChildren();
  }

  if (root.id === 'mcp-settings') {
    // Revalidate after the user returns from configuring another process.
    window.addEventListener('focus', revalidate);
  }
  async function revalidate() {
    const before = view;
    const reviewed = generation;
    if (closed || historyOpen || busy || !before || settingsKey(before.status) !== settingsKey(draft)) return;
    try {
      const fresh = await readView();
      if (closed || busy || view !== before || generation !== reviewed) return;
      if (!sameConnection(before, fresh) || fresh.language !== before.language) {
        clearToken();
        adopt(fresh);
        render();
      }
    } catch {
      if (closed || busy || view !== before || generation !== reviewed) return;
      clearToken();
      view = null;
      error = 'failed';
      render();
    }
  }

  perform();
  return dispose;
}

const nativeRoot = document.getElementById('mcp-settings');
if (nativeRoot && window.top === window && !window.opener) {
  const dispose = renderAgentSettings(nativeRoot, (command, args) => window.__TAURI__.core.invoke(command, args));
  window.addEventListener('pagehide', dispose, { once: true });
}
