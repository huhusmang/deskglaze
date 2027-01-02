"""A real Qt QMenu HWND for the optional Windows tray placement test.

Install PySide6-Essentials, then run cargo test live_qt_tray_anchor -- --ignored.
Only this process's native menu is shown, at zero alpha without activation.
QMenu.popup() would grab input. Use a native show on the same HWND instead.
"""
import argparse
import ctypes as ct
from ctypes import wintypes as wt
import sys
import time

from PySide6.QtCore import QEventLoop, Qt
from PySide6.QtWidgets import QApplication, QMenu, QWidget

user = ct.WinDLL("user32", use_last_error=True)
user.GetWindowLongW.argtypes = [wt.HWND, ct.c_int]
user.SetWindowLongW.argtypes = [wt.HWND, ct.c_int, wt.LONG]
user.SetLayeredWindowAttributes.argtypes = [wt.HWND, wt.DWORD, ct.c_ubyte, wt.DWORD]
user.GetWindowRect.argtypes = [wt.HWND, ct.POINTER(wt.RECT)]
user.SetWindowPos.argtypes = [wt.HWND, wt.HWND, ct.c_int, ct.c_int, ct.c_int, ct.c_int, wt.UINT]
user.ShowWindow.argtypes = [wt.HWND, ct.c_int]
user.IsWindowVisible.argtypes = [wt.HWND]
GWL_EXSTYLE = -20
WS_EX_NOACTIVATE = 0x08000000
WS_EX_LAYERED = 0x00080000
LWA_ALPHA = 2
SWP_NOZORDER = 4
SWP_NOACTIVATE = 0x10
SWP_SHOWWINDOW = 0x40
SW_HIDE = 0


def rect(hwnd):
    r = wt.RECT()
    if not user.GetWindowRect(hwnd, ct.byref(r)):
        raise ct.WinError(ct.get_last_error())
    return r.left, r.top, r.right - r.left, r.bottom - r.top


def position(hwnd, x, y, show=False):
    flags = SWP_NOZORDER | SWP_NOACTIVATE
    if show:
        flags |= SWP_SHOWWINDOW
    if not user.SetWindowPos(hwnd, None, x, y, 210, 160, flags):
        raise ct.WinError(ct.get_last_error())


def prepare(menu, x, y):
    menu.setAttribute(Qt.WidgetAttribute.WA_ShowWithoutActivating)
    menu.resize(210, 160)
    hwnd = int(menu.winId())
    position(hwnd, x, y)
    # Moving between screens can trigger WM_DPICHANGED and resize the HWND.
    if rect(hwnd) != (x, y, 210, 160):
        position(hwnd, x, y)
    if user.IsWindowVisible(hwnd) or rect(hwnd) != (x, y, 210, 160):
        raise RuntimeError("Expected a hidden 210x160 menu at the requested physical coordinates")
    style = user.GetWindowLongW(hwnd, GWL_EXSTYLE)
    safe = WS_EX_LAYERED | WS_EX_NOACTIVATE
    user.SetWindowLongW(hwnd, GWL_EXSTYLE, style | safe)
    if user.GetWindowLongW(hwnd, GWL_EXSTYLE) & safe != safe:
        raise RuntimeError("Cannot apply non-activating layered style")
    if not user.SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA):
        raise ct.WinError(ct.get_last_error())
    return hwnd


def observe(app, menu, hwnd, x, y, delay=0.5):
    try:
        position(hwnd, x, y, show=True)
        end = time.monotonic() + delay
        while time.monotonic() < end:
            app.processEvents(QEventLoop.ProcessEventsFlag.ExcludeUserInputEvents)
            time.sleep(0.005)
        if not user.IsWindowVisible(hwnd) or int(menu.winId()) != hwnd:
            raise RuntimeError("The expected native menu did not remain shown")
        return rect(hwnd)
    finally:
        user.ShowWindow(hwnd, SW_HIDE)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--probe", required=True, type=int, nargs=2, metavar=("X", "Y"))
    x, y = parser.parse_args().probe
    app = QApplication(["DeskGlazeTrayProbe"])
    menu = QMenu()
    menu.addAction("Open")
    menu.addAction("Close")
    hwnd = prepare(menu, x, y)
    tooltip = QWidget(None, Qt.WindowType.ToolTip)
    tip = prepare(tooltip, x, y)
    print("READY", flush=True)
    if sys.stdin.readline().strip() != "go":
        raise SystemExit("Expected go")
    # The first popup may be the icon's tooltip. Leave it where the app placed it.
    actual = observe(app, tooltip, tip, x, y, 0.12)
    if actual != (x, y, 210, 160):
        raise RuntimeError(f"The tray hook moved the tooltip to {actual}")
    print("RECT", *observe(app, menu, hwnd, x, y), flush=True)


if __name__ == "__main__":
    main()
