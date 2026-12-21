"""Target the disposable installed app and its opt-in QA tray control; no global input."""

import base64
import ctypes
from ctypes import wintypes as W
import os
from pathlib import Path
from queue import Empty, Queue
import subprocess
import threading
import time

from windows_conflict_smoke import windows_roots
from windows_mcp_write_profile import exact_path, file_id, require


E_FAIL = -2147467259
OVERFLOW_NOTICE = "::notice::QA tray overflow visible and owned icon ready"


def tray_overflow_allowed():
    expected = {
        "KH_QA_TRAY_OVERFLOW": "1", "GITHUB_REPOSITORY": "IgorSterkhov/snippets_helper",
        "GITHUB_JOB": "disposable-profile", "RUNNER_OS": "Windows", "GITHUB_EVENT_NAME": "push",
        "GITHUB_RUN_ATTEMPT": "1",
    }
    if any(os.environ.get(key) != value for key, value in expected.items()):
        return False
    try:
        return windows_roots() is not None
    except (RuntimeError, OSError, KeyError):
        return False


class MENUINFO(ctypes.Structure):
    _fields_ = [("size", W.DWORD), ("rect", W.RECT), ("menu", W.HMENU), ("window", W.HWND), ("flags", W.DWORD)]


class POINT(ctypes.Structure):
    _fields_ = [("x", ctypes.c_int32), ("y", ctypes.c_int32)]


class RECT(ctypes.Structure):
    _fields_ = [(name, ctypes.c_int32) for name in ("left", "top", "right", "bottom")]


class GUID(ctypes.Structure):
    _fields_ = [("data1", ctypes.c_uint32), ("data2", ctypes.c_uint16), ("data3", ctypes.c_uint16),
                ("data4", ctypes.c_ubyte * 8)]


class NOTIFYICONIDENTIFIER(ctypes.Structure):
    _fields_ = [("cbSize", ctypes.c_uint32), ("hWnd", W.HWND), ("uID", ctypes.c_uint32), ("guidItem", GUID)]


def wait_for(predicate, stage, *, seconds=15):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.1)
    require(False, stage)


def popup_timeout(state):
    cursor, hr, shell_window_seen = state
    # Keep these separate source locations for the CI redactor. Unavailable
    # means only that this controller could not observe a prerequisite.
    if cursor is None or hr is None:
        require(False, "tray popup timeout: diagnostic unknown")
    if cursor is False and hr != 0:
        require(False, "tray popup timeout: cursor and shell icon rect unavailable")
    if cursor is False:
        require(False, "tray popup timeout: cursor unavailable")
    if hr == 0:  # S_OK
        require(False, "tray popup timeout: both prerequisites available")
    if hr == 1:  # S_FALSE does not establish why the rectangle is unavailable.
        require(False, "tray popup timeout: shell icon rect S_FALSE")
    if hr == E_FAIL:
        if shell_window_seen is True:
            require(False, "tray popup timeout: shell icon rect E_FAIL; shell window observed")
        if shell_window_seen is False:
            require(False, "tray popup timeout: shell icon rect E_FAIL; shell window not observed")
        require(False, "tray popup timeout: shell icon rect E_FAIL; shell window unknown")
    require(False, "tray popup timeout: shell icon rect other HRESULT")


class OwnedWindows:
    def __init__(self, process, exe, tmp):
        _, _, runner = windows_roots()
        require(tmp.parent == runner and tmp.name.startswith("desktop-qa-")
                and exe == tmp / "nsis-current-user/keyboard-helper.exe", "owned app location")
        self.proc, self.exe = process, exact_path(exe)
        self.exe_id = file_id(exe)
        self._overflow_attempts = set()
        user = ctypes.WinDLL("user32", use_last_error=True)
        kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        self.callback = ctypes.WINFUNCTYPE(W.BOOL, W.HWND, W.LPARAM)

        def bind(lib, name, returns, *args):
            function = getattr(lib, name)
            function.restype, function.argtypes = returns, args
            return function

        self.enum = bind(user, "EnumWindows", W.BOOL, self.callback, W.LPARAM)
        self.enum_thread = bind(user, "EnumThreadWindows", W.BOOL, W.DWORD, self.callback, W.LPARAM)
        self.pid = bind(user, "GetWindowThreadProcessId", W.DWORD, W.HWND, ctypes.POINTER(W.DWORD))
        self.class_name = bind(user, "GetClassNameW", ctypes.c_int, W.HWND, W.LPWSTR, ctypes.c_int)
        self.title = bind(user, "GetWindowTextW", ctypes.c_int, W.HWND, W.LPWSTR, ctypes.c_int)
        self.visible = bind(user, "IsWindowVisible", W.BOOL, W.HWND)
        self.enabled = bind(user, "IsWindowEnabled", W.BOOL, W.HWND)
        self.find_child = bind(user, "FindWindowExW", W.HWND, W.HWND, W.HWND, W.LPCWSTR, W.LPCWSTR)
        self.post = bind(user, "PostMessageW", W.BOOL, W.HWND, W.UINT, W.WPARAM, W.LPARAM)
        self.send_timeout = bind(user, "SendMessageTimeoutW", W.LPARAM, W.HWND, W.UINT, W.WPARAM, W.LPARAM,
                                 W.UINT, W.UINT, ctypes.POINTER(W.WPARAM))
        self.menu_info = bind(user, "GetMenuBarInfo", W.BOOL, W.HWND, W.LONG, W.LONG, ctypes.POINTER(MENUINFO))
        self.menu_count = bind(user, "GetMenuItemCount", ctypes.c_int, W.HMENU)
        self.menu_text = bind(user, "GetMenuStringW", ctypes.c_int, W.HMENU, W.UINT, W.LPWSTR, ctypes.c_int, W.UINT)
        self.menu_id = bind(user, "GetMenuItemID", W.UINT, W.HMENU, ctypes.c_int)
        self.image = bind(kernel, "QueryFullProcessImageNameW", W.BOOL, W.HANDLE, W.DWORD,
                          W.LPWSTR, ctypes.POINTER(W.DWORD))
        self.terminate_process = bind(kernel, "TerminateProcess", W.BOOL, W.HANDLE, W.UINT)
        self.open_process = bind(kernel, "OpenProcess", W.HANDLE, W.DWORD, W.BOOL, W.DWORD)
        self.wait_handle = bind(kernel, "WaitForSingleObject", W.DWORD, W.HANDLE, W.DWORD)
        self.close_handle = bind(kernel, "CloseHandle", W.BOOL, W.HANDLE)
        self.windows_directory = bind(kernel, "GetSystemWindowsDirectoryW", W.UINT, W.LPWSTR, W.UINT)
        self.system_directory = bind(kernel, "GetSystemDirectoryW", W.UINT, W.LPWSTR, W.UINT)
        self.get_cursor_pos = self.shell_rect = self.get_shell_window = self._rect_pending = None
        try:
            self.get_cursor_pos = bind(user, "GetCursorPos", W.BOOL, ctypes.POINTER(POINT))
        except (AttributeError, OSError):
            pass
        try:
            self.get_shell_window = bind(user, "GetShellWindow", W.HWND)
        except (AttributeError, OSError):
            pass
        try:
            shell = ctypes.WinDLL("shell32", use_last_error=True)
            self.shell_rect = bind(shell, "Shell_NotifyIconGetRect", ctypes.c_int32,
                                   ctypes.POINTER(NOTIFYICONIDENTIFIER), ctypes.POINTER(RECT))
        except (AttributeError, OSError):
            pass
        self.alive()

    def alive(self):
        require(self.proc.poll() is None, "owned app exited")
        buf = ctypes.create_unicode_buffer(32768)
        count = W.DWORD(len(buf))
        require(self.image(int(self.proc._handle), 0, buf, ctypes.byref(count))
                and Path(buf.value) == self.exe and file_id(exact_path(self.exe)) == self.exe_id,
                "owned process image")

    def window_identity(self, hwnd):
        owner = W.DWORD()
        thread = self.pid(hwnd, ctypes.byref(owner))
        return thread, owner.value

    def thread(self, hwnd):
        thread, pid = self.window_identity(hwnd)
        return thread if pid == self.proc.pid else 0

    @staticmethod
    def text(getter, hwnd):
        buf = ctypes.create_unicode_buffer(256)
        size = getter(hwnd, buf, len(buf))
        return buf.value if 0 < size < len(buf) - 1 else ""

    def find(self, getter, name, *, thread=None, witness=None):
        self.alive()
        found = []
        witnessed = False
        lookup_error = None

        @self.callback
        def visit(hwnd, _):
            nonlocal witnessed, lookup_error
            try:
                owner = self.thread(hwnd)
                require(thread is None or owner == thread, "thread window ownership changed")
                if owner:
                    identity = self.text(getter, hwnd)
                    require(thread is None or identity, "thread window class unavailable")
                    if (hwnd, identity) == witness:
                        witnessed = True
                    if identity == name:
                        found.append(hwnd)
            except Exception as error:
                # Do not let ctypes consume/print a Python callback error.
                lookup_error = error
                return False
            return True

        enumerated = self.enum(visit, 0) if thread is None else self.enum_thread(thread, visit, 0)
        if lookup_error is not None:
            raise lookup_error
        require(enumerated, "enumerate app windows" if thread is None else "enumerate app thread windows")
        if thread is not None:
            # The known tray owner is a top-level window on this thread. An
            # empty/failed enumeration cannot prove that the menu is absent.
            require(witnessed, "tray owner missing from thread enumeration")
        require(len(found) <= 1, "ambiguous app window")
        return found[0] if found else None

    def send(self, hwnd, getter, name, message, wparam=0, lparam=0, *, thread=None, deadline=None, before_post=None):
        require(self.find(getter, name) == hwnd, "window ownership changed")
        if before_post is not None:
            before_post()
        # A shell recheck can outlive the app HWND's ownership.
        current_thread = self.thread(hwnd)
        require(current_thread and (thread is None or current_thread == thread), "window ownership changed")
        require(deadline is None or time.monotonic() < deadline, "owned window message deadline")
        require(self.post(hwnd, message, wparam, lparam), "owned window message")

    def hide_main(self):
        name = "Keyboard Helper"
        hwnd = wait_for(lambda: self.find(self.title, name), "main window")
        require(self.visible(hwnd), "main window initially visible")
        self.send(hwnd, self.title, name, 0x0010)  # WM_CLOSE, overridden to hide in the product
        wait_for(lambda: self.find(self.title, name) == hwnd and not self.visible(hwnd), "main window hidden")
        return hwnd

    def main_visible(self, hwnd):
        require(self.find(self.title, "Keyboard Helper") == hwnd and self.thread(hwnd),
                "original main window ownership")
        return bool(self.visible(hwnd))

    def interrupt(self):
        # A concurrent exit must not count as a successful interruption.
        # Unlike Popen.terminate(), check the native call and require our
        # distinct exit code on this original handle; never reopen by PID.
        status = 0x4B48
        self.alive()
        require(self.terminate_process(int(self.proc._handle), status), "interrupt owned app")
        require(self.proc.wait(timeout=15) == status, "owned app interruption status")

    def probe_rect(self, owner, thread, sample_until, *, terminal):
        if self.shell_rect is None or time.monotonic() >= sample_until:
            return None
        if self._rect_pending is not None:
            probe_owner, probe_thread, replies = self._rect_pending
            try:
                # Discard completed observations from previous samples, not
                # ownership errors from a still-current owner.
                _, error = replies.get_nowait()
            except Empty:
                # Do not let a previous query that finishes during this
                # sample masquerade as fresh evidence.
                return None
            else:
                self._rect_pending = None
                if error is not None and (probe_owner, probe_thread) == (owner, thread):
                    raise error
        if self._rect_pending is None:
            replies = Queue(maxsize=1)

            def read_rect():
                try:
                    require(self.thread(owner) == thread, "tray ownership changed during shell diagnostic")
                except Exception as error:
                    replies.put((None, error))
                    return
                if time.monotonic() >= sample_until:
                    replies.put((None, None))
                    return
                # tray-icon 0.21.3: the one TrayIconBuilder::new takes counter
                # 1; the Windows icon takes 2. This ID is diagnostic only.
                try:
                    identifier = NOTIFYICONIDENTIFIER(ctypes.sizeof(NOTIFYICONIDENTIFIER), owner, 2)
                    hr = self.shell_rect(ctypes.byref(identifier), ctypes.byref(RECT()))
                except Exception:
                    hr = None
                shell_window_seen = None
                if (terminal and hr == E_FAIL and self.get_shell_window is not None
                        and time.monotonic() < sample_until):
                    try:
                        shell_window_seen = bool(self.get_shell_window())
                    except Exception:
                        pass
                replies.put(((hr, shell_window_seen), None))

            # Keep at most one read-only shell sample outstanding. A hung
            # native call leaves the entire sample unknown.
            try:
                threading.Thread(target=read_rect, daemon=True).start()
            except (RuntimeError, OSError):
                return None
            self._rect_pending = owner, thread, replies
        probe_owner, probe_thread, replies = self._rect_pending
        remaining = sample_until - time.monotonic()
        if remaining <= 0:
            return None
        try:
            result, error = replies.get(timeout=remaining)
        except Empty:
            return None
        self._rect_pending = None
        if (probe_owner, probe_thread) != (owner, thread):
            return None
        if error is not None:
            raise error
        return result if time.monotonic() < sample_until else None

    def probe_popup_dependencies(self, owner, thread, sample_until, *, terminal=False):
        try:
            # The input-desktop check applies to the calling thread.
            cursor = bool(self.get_cursor_pos(ctypes.byref(POINT()))) if self.get_cursor_pos else None
        except Exception:
            cursor = None
        hr, shell_window_seen = self.probe_rect(owner, thread, sample_until, terminal=terminal) or (None, None)
        return cursor, hr, shell_window_seen

    @staticmethod
    def native_directory(getter):
        buf = ctypes.create_unicode_buffer(32768)
        require(0 < getter(buf, len(buf)) < len(buf) and Path(buf.value).is_absolute(), "tray system directory")
        return Path(buf.value)

    def chevron_identity(self, hwnd, pid, deadline):
        """UI Automation observes this one HWND; the child gets no profile or test secrets."""
        if not (0 < hwnd <= 0xffffffff and 0 < pid <= 0xffffffff):
            return False
        root = self.native_directory(self.windows_directory)
        system = self.native_directory(self.system_directory)
        powershell = system / "WindowsPowerShell/v1.0/powershell.exe"
        # NativeWindowHandle is a signed Int32; compare the unsigned HWND bits.
        script = f"""
$ErrorActionPreference = 'Stop'
$stage = 3
try {{
    Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
    $stage = 4
    # Reflection provides a managed caller for .NET UIA's default proxy initialization.
    $element = [System.Windows.Automation.AutomationElement].GetMethod('FromHandle').Invoke($null, [object[]]@([IntPtr]([long]{hwnd})))
    if ($null -eq $element) {{ exit 4 }}
    $stage = 5
    $item = $element.Current
    if ($item.ProcessId -ne {pid} -or (([long]$item.NativeWindowHandle) -band 4294967295L) -ne {hwnd}) {{ exit 10 }}
    if ($item.ControlType.Id -ne 50000) {{ exit 11 }}
    if ([string]::Equals($item.Name, 'Notification Chevron', [StringComparison]::OrdinalIgnoreCase) -or
        [string]::Equals($item.Name, 'Show hidden icons', [StringComparison]::OrdinalIgnoreCase)) {{ exit 0 }}
}} catch {{ exit $stage }}
exit 10
"""
        encoded = base64.b64encode(script.encode("utf-16-le")).decode("ascii")
        started = time.monotonic()
        remaining = deadline - started
        require(remaining > 0, "tray overflow UI Automation deadline before start")
        allowance = min(8, remaining)
        launch_failed = timed_out = False
        result = None
        try:
            result = subprocess.run([str(powershell), "-NoProfile", "-NonInteractive", "-NoLogo",
                                     "-EncodedCommand", encoded], cwd=system, env={"SystemRoot": str(root)},
                                    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                    timeout=allowance, creationflags=0x08000000)  # CREATE_NO_WINDOW
        except OSError:
            launch_failed = True
        except subprocess.TimeoutExpired:
            timed_out = True
        # Report only fixed source locations, outside the handlers so raw
        # exceptions (including any child data) are not kept in the chain.
        require(not launch_failed, "tray overflow UI Automation could not start")
        require(not timed_out, "tray overflow UI Automation child timed out")
        returned = time.monotonic()
        require(returned < deadline and returned - started < allowance,
                "tray overflow UI Automation returned after deadline")
        require(type(result) is subprocess.CompletedProcess and type(result.returncode) is int,
                "tray overflow UI Automation malformed child result")
        status = result.returncode
        require(status != 3, "tray overflow UI Automation assembly load failed")
        require(status != 4, "tray overflow UI Automation element lookup failed")
        require(status != 5, "tray overflow UI Automation property checks failed")
        require(status != 11, "tray overflow chevron UI Automation control type")
        # Do not mistake PowerShell's generic nonzero exit for a verified mismatch.
        require(status in (0, 10), "tray overflow UI Automation unexpected child status")
        return status == 0

    def overflow_windows(self, shell, shell_identity, process):
        require(self.wait_handle(process, 0) == 0x102, "tray overflow Explorer process")  # WAIT_TIMEOUT: still live
        require(self.get_shell_window() == shell and self.window_identity(shell) == shell_identity,
                "tray overflow Explorer ownership changed")
        top = {"Shell_TrayWnd": [], "NotifyIconOverflowWindow": []}
        seen_shell = False
        complete = True

        @self.callback
        def visit(hwnd, _):
            nonlocal seen_shell, complete
            try:
                seen_shell |= hwnd == shell
                kind = self.text(self.class_name, hwnd)
                if kind in top:
                    top[kind].append(hwnd)
                return bool(kind)
            except Exception:
                # Never print callback exceptions or window data from ctypes.
                complete = False
                return False

        # EnumWindows uses this thread's desktop, as does the owned app lookup.
        require(self.enum(visit, 0) and complete and seen_shell, "tray overflow Explorer desktop")
        bars = top["Shell_TrayWnd"]
        require(len(bars) == 1, "tray overflow unique taskbar")
        bar = bars[0]
        notify = self.find_child(bar, None, "TrayNotifyWnd", None)
        require(notify and not self.find_child(bar, notify, "TrayNotifyWnd", None), "tray overflow notification area")
        button = self.find_child(notify, None, "Button", None)
        require(button and not self.find_child(notify, button, "Button", None), "tray overflow unique chevron")
        pid = shell_identity[1]
        chain = tuple((hwnd, *self.window_identity(hwnd)) for hwnd in (bar, notify, button))
        require(all(tid and owner == pid for _, tid, owner in chain), "tray overflow child ownership")
        require(all(self.visible(hwnd) and self.enabled(hwnd) for hwnd, _, _ in chain),
                "tray overflow chevron not available")
        lists = top["NotifyIconOverflowWindow"]
        require(len(lists) <= 1, "tray overflow unique list")
        flyout = lists[0] if lists else None
        if flyout:
            tid, owner = self.window_identity(flyout)
            require(tid and owner == pid, "tray overflow list ownership")
            return chain, (flyout, tid), bool(self.visible(flyout))
        return chain, None, False

    def reveal_overflow(self, owner, thread, find_popup, deadline, action, post_callback):
        require(time.monotonic() < deadline, "tray overflow preparation deadline")
        shell = self.get_shell_window() if self.get_shell_window else None
        require(shell, "tray overflow Explorer shell")
        identity = self.window_identity(shell)
        require(all(identity) and identity[1] != self.proc.pid, "tray overflow Explorer PID")
        # SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION. Never obtain a write handle.
        process = self.open_process(0x101000, False, identity[1])
        require(process, "tray overflow Explorer handle")
        try:
            buf = ctypes.create_unicode_buffer(32768)
            count = W.DWORD(len(buf))
            require(self.image(process, 0, buf, ctypes.byref(count))
                    and Path(buf.value) == self.native_directory(self.windows_directory) / "explorer.exe",
                    "tray overflow Explorer image")

            def windows():
                return self.overflow_windows(shell, identity, process)

            def sample():
                now = time.monotonic()
                state = self.probe_popup_dependencies(owner, thread, min(now + 0.05, deadline))
                # The subsequent ownership checks consume part of the same
                # small freshness window; a slow check cannot license input.
                return state[:2], min(now + 0.25, deadline)

            chain, original_list, visible = windows()
            require(not visible, "tray overflow list initially closed")
            button = chain[-1][0]
            verified = self.chevron_identity(button, identity[1], deadline)
            require(verified is not None, "tray overflow UI Automation query failed or timed out")
            require(verified, "tray overflow chevron UI Automation identity")
            (cursor, hr), fresh_until = sample()
            require(cursor is True and hr in (0, 1), "tray overflow pre-click readiness")
            require(find_popup() is None, "tray overflow app menu before click")
            require(windows() == (chain, original_list, False), "tray overflow target changed before click")
            remaining_ms = int((deadline - time.monotonic()) * 1000)
            require(remaining_ms > 0, "tray overflow pre-click deadline")
            require(time.monotonic() < fresh_until, "tray overflow stale pre-click sample")
            if hr == 0:  # The ordinary icon recovered during the UIA lookup.
                return False
            require(action not in self._overflow_attempts, "tray overflow click already attempted for this action")
            self._overflow_attempts.add(action)
            result = W.WPARAM()
            # BM_CLICK only on the verified control. Never retry a failed or
            # timed-out send: Explorer may already have processed the message.
            require(self.send_timeout(button, 0x00F5, 0, 0, 0x23, min(1500, remaining_ms), ctypes.byref(result)),
                    "tray overflow click failed or timed out")

            def check_list(current, expected):
                current_chain, current_list, shown = current
                require(current_chain == chain, "tray overflow chevron changed after click")
                require(expected is None or current_list == expected, "tray overflow list changed after click")
                return current_list, shown

            observed_visible = False
            known_list = original_list
            while time.monotonic() < deadline:
                require(find_popup() is None, "tray overflow app menu before callback")
                known_list, shown = check_list(windows(), known_list)
                require(shown or not observed_visible, "tray overflow list closed while waiting for icon")
                if shown:
                    (cursor, hr), fresh_until = sample()
                    require(cursor is True and hr in (0, 1), "tray overflow post-click readiness")
                    require(find_popup() is None, "tray overflow app menu while confirming icon")

                    def check_visible_list():
                        _, still_shown = check_list(windows(), known_list)
                        require(still_shown, "tray overflow list closed before callback")

                    if hr == 0:
                        require(time.monotonic() < fresh_until, "tray overflow stale post-click sample")
                        # send() rechecks the app owner; only then recheck Explorer
                        # and post, with the original Explorer process handle held.
                        post_callback(fresh_until, check_visible_list)
                        return True
                    check_visible_list()
                observed_visible = shown
                remaining = deadline - time.monotonic()
                if remaining > 0:
                    time.sleep(min(0.1, remaining))
            require(False, "tray overflow visible list and icon transition timeout")
        finally:
            require(self.close_handle(process), "tray overflow release Explorer handle")

    def tray(self, action):
        require(action in ("Открыть", "Выход"), "tray action")
        deadline = time.monotonic() + 15
        tray_class = "tray_icon_app"
        owner = wait_for(lambda: self.find(self.class_name, tray_class), "tray owner")
        thread = self.thread(owner)
        require(thread, "tray owner thread")

        def find_popup():
            require(self.find(self.class_name, tray_class) == owner and self.thread(owner) == thread,
                    "tray owner ownership changed")
            return self.find(self.class_name, "#32768", thread=thread, witness=(owner, tray_class))

        start = time.monotonic()
        ready_until = min(start + 1, deadline)
        cursor = hr = None
        while time.monotonic() < ready_until:
            require(find_popup() is None, "tray menu initially closed")
            cursor, hr, _ = self.probe_popup_dependencies(owner, thread, min(time.monotonic() + 0.05, ready_until))
            if cursor is not False and (hr is None or hr == 0):
                break
            remaining = ready_until - time.monotonic()
            if remaining > 0:
                time.sleep(min(0.1, remaining))
        require(find_popup() is None, "tray menu initially closed")

        def post_callback(until, before_post=None):
            # 6002 with WM_RBUTTONDOWN, as consumed by tray-icon 0.21.3.
            self.send(owner, self.class_name, tray_class, 6002, 0, 0x0204, thread=thread,
                      deadline=until, before_post=before_post)

        revealed = (cursor is True and hr == 1 and tray_overflow_allowed()
                    and self.reveal_overflow(owner, thread, find_popup, deadline, action, post_callback))
        if revealed:
            print(OVERFLOW_NOTICE, flush=True)
        else:
            # Local probes remain advisory on the ordinary path.
            post_callback(deadline)

        timeout_state = None
        popup = None
        while time.monotonic() < deadline:
            candidate = find_popup()
            now = time.monotonic()
            remaining = deadline - now
            if remaining <= 0:
                break
            if candidate:
                popup = candidate
                break
            if timeout_state is None and remaining <= 0.25:
                timeout_state = self.probe_popup_dependencies(owner, thread, min(now + 0.05, deadline), terminal=True)
            remaining = deadline - time.monotonic()
            if remaining > 0:
                time.sleep(min(0.1, remaining))
        if popup is None:
            popup_timeout(timeout_state or (None, None, None))

        def read_menu():
            info = MENUINFO(size=ctypes.sizeof(MENUINFO))
            if not self.menu_info(popup, -4, 0, ctypes.byref(info)) or not info.menu:
                return None
            require(self.menu_count(info.menu) == 2, "expected two tray items")
            items = {}
            for index in range(2):
                buf = ctypes.create_unicode_buffer(128)
                require(0 < self.menu_text(info.menu, index, buf, len(buf), 0x400) < len(buf) - 1,
                        "tray item label")  # MF_BYPOSITION
                identifier = self.menu_id(info.menu, index)
                require(0 < identifier <= 0xffff and identifier not in items.values(), "tray item ID")
                items[buf.value] = identifier
            require(set(items) == {"Открыть", "Выход"}, "expected app tray labels")
            return info.menu, items

        menu = wait_for(read_menu, "app tray menu")
        require(find_popup() == popup, "tray menu changed before cancel")
        if revealed:
            require(read_menu() == menu and find_popup() == popup, "tray overflow observed menu changed")
        result = W.WPARAM()
        require(self.send_timeout(owner, 0x001F, 0, 0, 0x0002, 1500, ctypes.byref(result)), "cancel owned menu")

        def dismissed():
            current = find_popup()
            if revealed:
                require(current is None or current == popup, "tray overflow menu replaced during dismissal")
            return current is None

        wait_for(dismissed, "tray popup dismissed")
        self.send(owner, self.class_name, tray_class, 0x0111, menu[1][action], thread=thread)  # observed WM_COMMAND

    def quit(self):
        self.tray("Выход")
        require(self.proc.wait(timeout=15) == 0, "graceful exit code")


def assert_executable_released(helper):
    # An executable mapped by a surviving helper cannot be opened for writing.
    # OPEN_EXISTING does not truncate or write any bytes.
    _, _, runner = windows_roots()
    install = helper.parent
    tmp = install.parent
    require(tmp.parent == runner and tmp.name.startswith("desktop-qa-")
            and install.name == "nsis-current-user" and helper.name == "keyboard-helper-mcp.exe",
            "released helper provenance")
    exact_path(helper)
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    open_file = kernel.CreateFileW
    open_file.argtypes = [W.LPCWSTR, W.DWORD, W.DWORD, W.LPVOID, W.DWORD, W.DWORD, W.HANDLE]
    open_file.restype = W.HANDLE
    close = kernel.CloseHandle
    close.argtypes, close.restype = [W.HANDLE], W.BOOL
    handle = open_file(str(helper), 0x40000000, 0, None, 3, 0, None)  # GENERIC_WRITE / OPEN_EXISTING
    require(handle not in (None, ctypes.c_void_p(-1).value), "helper image released")
    require(close(handle), "released image handle")
