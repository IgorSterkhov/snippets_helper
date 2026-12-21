"""Target only windows of the exact disposable installed process; no global input."""

import ctypes
from ctypes import wintypes as W
from pathlib import Path
import time

from windows_conflict_smoke import windows_roots
from windows_mcp_write_profile import exact_path, file_id, require


class MENUINFO(ctypes.Structure):
    _fields_ = [("size", W.DWORD), ("rect", W.RECT), ("menu", W.HMENU), ("window", W.HWND), ("flags", W.DWORD)]


def wait_for(predicate, stage, *, seconds=15):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.1)
    require(False, stage)


class OwnedWindows:
    def __init__(self, process, exe, tmp):
        _, _, runner = windows_roots()
        require(tmp.parent == runner and tmp.name.startswith("desktop-qa-")
                and exe == tmp / "nsis-current-user/keyboard-helper.exe", "owned app location")
        self.proc, self.exe = process, exact_path(exe)
        self.exe_id = file_id(exe)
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
        self.post = bind(user, "PostMessageW", W.BOOL, W.HWND, W.UINT, W.WPARAM, W.LPARAM)
        self.send_timeout = bind(user, "SendMessageTimeoutW", W.LPARAM, W.HWND, W.UINT, W.WPARAM, W.LPARAM,
                                 W.UINT, W.UINT, ctypes.POINTER(W.WPARAM))
        self.menu_info = bind(user, "GetMenuBarInfo", W.BOOL, W.HWND, W.LONG, W.LONG, ctypes.POINTER(MENUINFO))
        self.menu_count = bind(user, "GetMenuItemCount", ctypes.c_int, W.HMENU)
        self.menu_text = bind(user, "GetMenuStringW", ctypes.c_int, W.HMENU, W.UINT, W.LPWSTR, ctypes.c_int, W.UINT)
        self.menu_id = bind(user, "GetMenuItemID", W.UINT, W.HMENU, ctypes.c_int)
        self.image = bind(kernel, "QueryFullProcessImageNameW", W.BOOL, W.HANDLE, W.DWORD,
                          W.LPWSTR, ctypes.POINTER(W.DWORD))
        self.alive()

    def alive(self):
        require(self.proc.poll() is None, "owned app exited")
        buf = ctypes.create_unicode_buffer(32768)
        count = W.DWORD(len(buf))
        require(self.image(int(self.proc._handle), 0, buf, ctypes.byref(count))
                and Path(buf.value) == self.exe and file_id(exact_path(self.exe)) == self.exe_id,
                "owned process image")

    def thread(self, hwnd):
        owner = W.DWORD()
        thread = self.pid(hwnd, ctypes.byref(owner))
        return thread if owner.value == self.proc.pid else 0

    @staticmethod
    def text(getter, hwnd):
        buf = ctypes.create_unicode_buffer(256)
        size = getter(hwnd, buf, len(buf))
        return buf.value if 0 < size < len(buf) - 1 else ""

    def find(self, getter, name, *, thread=None):
        self.alive()
        found = []

        @self.callback
        def visit(hwnd, _):
            owner = self.thread(hwnd)
            if owner and (thread is None or owner == thread) and self.text(getter, hwnd) == name:
                found.append(hwnd)
            return True

        if thread is None:
            require(self.enum(visit, 0), "enumerate app windows")
        else:
            self.enum_thread(thread, visit, 0)  # zero also means no windows
        require(len(found) <= 1, "ambiguous app window")
        return found[0] if found else None

    def send(self, hwnd, getter, name, message, wparam=0, lparam=0, *, thread=None):
        require(self.find(getter, name, thread=thread) == hwnd and self.thread(hwnd), "window ownership changed")
        require(self.post(hwnd, message, wparam, lparam), "owned window message")

    def hide_main(self):
        name = "Keyboard Helper"
        hwnd = wait_for(lambda: self.find(self.title, name), "main window")
        require(self.visible(hwnd), "main window initially visible")
        self.send(hwnd, self.title, name, 0x0010)  # WM_CLOSE, overridden to hide in the product
        wait_for(lambda: self.find(self.title, name) == hwnd and not self.visible(hwnd), "main window hidden")
        return hwnd

    def tray(self, action):
        require(action in ("Открыть", "Выход"), "tray action")
        tray_class = "tray_icon_app"
        owner = wait_for(lambda: self.find(self.class_name, tray_class), "tray owner")
        thread = self.thread(owner)
        require(thread and self.find(self.class_name, "#32768", thread=thread) is None, "tray menu initially closed")
        self.send(owner, self.class_name, tray_class, 6002, 0, 0x0204)  # actual tray callback, WM_RBUTTONDOWN
        popup = wait_for(lambda: self.find(self.class_name, "#32768", thread=thread), "tray popup")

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
            return items

        items = wait_for(read_menu, "app tray menu")
        require(self.find(self.class_name, "#32768", thread=thread) == popup
                and self.find(self.class_name, tray_class) == owner and self.thread(owner) == thread,
                "tray menu changed before cancel")
        result = W.WPARAM()
        require(self.send_timeout(owner, 0x001F, 0, 0, 0x0002, 1500, ctypes.byref(result)), "cancel owned menu")
        wait_for(lambda: self.find(self.class_name, "#32768", thread=thread) is None, "tray popup dismissed")
        self.send(owner, self.class_name, tray_class, 0x0111, items[action])  # observed menu's WM_COMMAND

    def quit(self):
        self.tray("Выход")
        require(self.proc.wait(timeout=15) == 0, "graceful exit code")


def assert_executable_released(profile):
    # An executable mapped by a surviving helper cannot be opened for writing.
    # OPEN_EXISTING does not truncate or write any bytes.
    roaming, _, runner = windows_roots()
    require(roaming == profile.roaming and runner == profile.runner_temp, "released helper provenance")
    profile.check_paths(profile.db, profile.helper)
    helper = profile.helper
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    open_file = kernel.CreateFileW
    open_file.argtypes = [W.LPCWSTR, W.DWORD, W.DWORD, W.LPVOID, W.DWORD, W.DWORD, W.HANDLE]
    open_file.restype = W.HANDLE
    close = kernel.CloseHandle
    close.argtypes, close.restype = [W.HANDLE], W.BOOL
    handle = open_file(str(helper), 0x40000000, 0, None, 3, 0, None)  # GENERIC_WRITE / OPEN_EXISTING
    require(handle not in (None, ctypes.c_void_p(-1).value), "helper image released")
    require(close(handle), "released image handle")
