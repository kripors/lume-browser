#!/usr/bin/env python3
"""Minimal Win32 UI, UI Automation & PNG screenshot helper (plain Python 3 stdlib).

Safe to import / compile on macOS and Linux; Win32/UIA calls run only on Windows.
"""

import ctypes
import json
import os
import struct
import subprocess
import time
import zlib

IS_WINDOWS = os.name == "nt"


def _write_png_rgb(path, width, height, rgb_bytes):
    """Write a 24-bit RGB PNG using only stdlib struct + zlib."""

    def chunk(tag, data):
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    stride = width * 3
    raw = bytearray()
    for y in range(height):
        raw.append(0)  # filter type 0 (None)
        raw.extend(rgb_bytes[y * stride : (y + 1) * stride])

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    data = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 6))
        + chunk(b"IEND", b"")
    )
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    with open(path, "wb") as f:
        f.write(data)


def _ps_quote(text):
    """Single-quote a literal string for PowerShell."""
    return "'" + str(text).replace("'", "''") + "'"


if IS_WINDOWS:
    from ctypes import wintypes

    user32 = ctypes.windll.user32
    gdi32 = ctypes.windll.gdi32

    SW_RESTORE = 9
    WM_CLOSE = 0x0010
    WM_COMMAND = 0x0111
    BM_CLICK = 0x00F5
    IDOK = 1
    IDCANCEL = 2
    VK_RETURN = 0x0D
    VK_ESCAPE = 0x1B
    VK_CONTROL = 0x11
    VK_SHIFT = 0x10
    VK_TAB = 0x09
    VK_L = 0x4C
    VK_A = 0x41
    VK_W = 0x57
    VK_1 = 0x31
    VK_2 = 0x32
    VK_PLUS = 0xBB
    KEYEVENTF_KEYUP = 0x0002
    INPUT_MOUSE = 0
    INPUT_KEYBOARD = 1
    MOUSEEVENTF_LEFTDOWN = 0x0002
    MOUSEEVENTF_LEFTUP = 0x0004
    SRCCOPY = 0x00CC0020
    BI_RGB = 0
    DIB_RGB_COLORS = 0

    class RECT(ctypes.Structure):
        _fields_ = [
            ("left", ctypes.c_long),
            ("top", ctypes.c_long),
            ("right", ctypes.c_long),
            ("bottom", ctypes.c_long),
        ]

    class BITMAPINFOHEADER(ctypes.Structure):
        _fields_ = [
            ("biSize", wintypes.DWORD),
            ("biWidth", wintypes.LONG),
            ("biHeight", wintypes.LONG),
            ("biPlanes", wintypes.WORD),
            ("biBitCount", wintypes.WORD),
            ("biCompression", wintypes.DWORD),
            ("biSizeImage", wintypes.DWORD),
            ("biXPelsPerMeter", wintypes.LONG),
            ("biYPelsPerMeter", wintypes.LONG),
            ("biClrUsed", wintypes.DWORD),
            ("biClrImportant", wintypes.DWORD),
        ]

    class BITMAPINFO(ctypes.Structure):
        _fields_ = [("bmiHeader", BITMAPINFOHEADER), ("bmiColors", wintypes.DWORD * 3)]

    class MOUSEINPUT(ctypes.Structure):
        _fields_ = [
            ("dx", wintypes.LONG),
            ("dy", wintypes.LONG),
            ("mouseData", wintypes.DWORD),
            ("dwFlags", wintypes.DWORD),
            ("time", wintypes.DWORD),
            ("dwExtraInfo", ctypes.c_size_t),
        ]

    class KEYBDINPUT(ctypes.Structure):
        _fields_ = [
            ("wVk", wintypes.WORD),
            ("wScan", wintypes.WORD),
            ("dwFlags", wintypes.DWORD),
            ("time", wintypes.DWORD),
            ("dwExtraInfo", ctypes.c_size_t),
        ]

    class _INPUT_UNION(ctypes.Union):
        _fields_ = [("mi", MOUSEINPUT), ("ki", KEYBDINPUT)]

    class INPUT(ctypes.Structure):
        _fields_ = [("type", wintypes.DWORD), ("u", _INPUT_UNION)]

    WNDENUMPROC = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)

    def get_real_appdata():
        """Return Windows Known Folder Roaming AppData (what Rust `dirs` crate uses)."""
        try:
            out = subprocess.check_output(
                [
                    "powershell",
                    "-NoProfile",
                    "-Command",
                    "[Environment]::GetFolderPath('ApplicationData')",
                ],
                text=True,
                timeout=10,
            ).strip()
            if out:
                return out
        except Exception:
            pass
        return os.environ.get("APPDATA", "")

    def get_window_text(hwnd):
        length = user32.GetWindowTextLengthW(hwnd)
        buf = ctypes.create_unicode_buffer(length + 1)
        user32.GetWindowTextW(hwnd, buf, length + 1)
        return buf.value

    def get_class_name(hwnd):
        buf = ctypes.create_unicode_buffer(256)
        user32.GetClassNameW(hwnd, buf, 256)
        return buf.value

    def enum_windows_for_pid(pid, title_contains=None, visible_only=True):
        found = []

        def cb(hwnd, _):
            if visible_only and not user32.IsWindowVisible(hwnd):
                return True
            win_pid = wintypes.DWORD(0)
            user32.GetWindowThreadProcessId(hwnd, ctypes.byref(win_pid))
            if win_pid.value != pid:
                return True
            title = get_window_text(hwnd)
            if title_contains is not None and title_contains.lower() not in title.lower():
                return True
            found.append((hwnd, title))
            return True

        user32.EnumWindows(WNDENUMPROC(cb), 0)
        return found

    def enum_child_windows(parent_hwnd):
        found = []

        def cb(hwnd, _):
            found.append((hwnd, get_class_name(hwnd), get_window_text(hwnd)))
            return True

        user32.EnumChildWindows(parent_hwnd, WNDENUMPROC(cb), 0)
        return found

    def find_main_window(pid, timeout=20.0):
        deadline = time.time() + timeout
        while time.time() < deadline:
            wins = [w for w in enum_windows_for_pid(pid) if "lume" in w[1].lower()]
            if wins:
                return wins[0][0]
            time.sleep(0.2)
        raise RuntimeError(f"Lume window not found for pid {pid}")

    def find_dialog_window(pid, title_substring, timeout=8.0):
        """Find a top-level dialog window owned by `pid` whose title contains `title_substring`."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            wins = enum_windows_for_pid(pid, title_contains=title_substring)
            if wins:
                return wins[0]
            time.sleep(0.1)
        return None

    def press_dialog_button(dlg_hwnd, command_id, labels=()):
        """Click a native Win32 dialog button by matching text (BM_CLICK) or fallback WM_COMMAND."""
        wanted = {s.lower().replace("&", "") for s in labels}
        for child, cls, text in enum_child_windows(dlg_hwnd):
            if cls.lower() == "button":
                norm = text.lower().replace("&", "").strip()
                if wanted and norm in wanted:
                    user32.SendMessageW(child, BM_CLICK, 0, 0)
                    return True
                ctrl_id = user32.GetDlgCtrlID(child)
                if ctrl_id == command_id:
                    user32.SendMessageW(child, BM_CLICK, 0, 0)
                    return True
        user32.PostMessageW(dlg_hwnd, WM_COMMAND, command_id, 0)
        return True

    def set_dialog_edit_text(dlg_hwnd, text):
        """Set text in the first Edit child control of a prompt dialog."""
        WM_SETTEXT = 0x000C
        for child, cls, _ in enum_child_windows(dlg_hwnd):
            if cls.lower() == "edit":
                user32.SendMessageW(child, WM_SETTEXT, 0, ctypes.c_wchar_p(text))
                return True
        return False

    def focus_window(hwnd):
        user32.ShowWindow(hwnd, SW_RESTORE)
        user32.SetForegroundWindow(hwnd)
        time.sleep(0.15)

    def get_window_rect(hwnd):
        r = RECT()
        user32.GetWindowRect(hwnd, ctypes.byref(r))
        return (r.left, r.top, r.right, r.bottom)

    def capture_screen_png(path, hwnd=None):
        """Capture the full screen (or a window rect) and save as RGB PNG."""
        if hwnd is not None:
            left, top, right, bottom = get_window_rect(hwnd)
            width = max(1, right - left)
            height = max(1, bottom - top)
        else:
            left, top = 0, 0
            width = user32.GetSystemMetrics(0)
            height = user32.GetSystemMetrics(1)

        hdc_screen = user32.GetDC(0)
        hdc_mem = gdi32.CreateCompatibleDC(hdc_screen)
        hbmp = gdi32.CreateCompatibleBitmap(hdc_screen, width, height)
        old = gdi32.SelectObject(hdc_mem, hbmp)
        gdi32.BitBlt(hdc_mem, 0, 0, width, height, hdc_screen, left, top, SRCCOPY)

        bmi = BITMAPINFO()
        bmi.bmiHeader.biSize = ctypes.sizeof(BITMAPINFOHEADER)
        bmi.bmiHeader.biWidth = width
        bmi.bmiHeader.biHeight = -height  # top-down
        bmi.bmiHeader.biPlanes = 1
        bmi.bmiHeader.biBitCount = 24
        bmi.bmiHeader.biCompression = BI_RGB
        stride = ((width * 3 + 3) // 4) * 4
        buf = (ctypes.c_ubyte * (stride * height))()
        gdi32.GetDIBits(hdc_mem, hbmp, 0, height, buf, ctypes.byref(bmi), DIB_RGB_COLORS)

        gdi32.SelectObject(hdc_mem, old)
        gdi32.DeleteObject(hbmp)
        gdi32.DeleteDC(hdc_mem)
        user32.ReleaseDC(0, hdc_screen)

        raw_bgr = bytes(buf)
        rgb = bytearray(width * height * 3)
        for y in range(height):
            row = raw_bgr[y * stride : y * stride + width * 3]
            dst = y * width * 3
            rgb[dst : dst + width * 3 : 3] = row[2::3]
            rgb[dst + 1 : dst + width * 3 : 3] = row[1::3]
            rgb[dst + 2 : dst + width * 3 : 3] = row[0::3]
        _write_png_rgb(path, width, height, rgb)

    def send_key(vk, down=True):
        inp = INPUT()
        inp.type = INPUT_KEYBOARD
        inp.u.ki.wVk = vk
        inp.u.ki.dwFlags = 0 if down else KEYEVENTF_KEYUP
        user32.SendInput(1, ctypes.byref(inp), ctypes.sizeof(INPUT))

    def press_combo(*vks):
        for vk in vks:
            send_key(vk, True)
            time.sleep(0.03)
        for vk in reversed(vks):
            send_key(vk, False)
            time.sleep(0.03)
        time.sleep(0.1)

    def send_unicode_text(text):
        KEYEVENTF_UNICODE = 0x0004
        for ch in text:
            code = ord(ch)
            for flags in (KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP):
                inp = INPUT()
                inp.type = INPUT_KEYBOARD
                inp.u.ki.wScan = code
                inp.u.ki.dwFlags = flags
                user32.SendInput(1, ctypes.byref(inp), ctypes.sizeof(INPUT))
            time.sleep(0.005)
        time.sleep(0.05)

    def click_screen(x, y):
        user32.SetCursorPos(int(x), int(y))
        time.sleep(0.05)
        for flags in (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP):
            inp = INPUT()
            inp.type = INPUT_MOUSE
            inp.u.mi.dwFlags = flags
            user32.SendInput(1, ctypes.byref(inp), ctypes.sizeof(INPUT))
        time.sleep(0.1)

    def close_window(hwnd):
        user32.PostMessageW(hwnd, WM_CLOSE, 0, 0)

    def uia_find_and_invoke(hwnd, names, timeout=8.0, control_types=("Button",)):
        """Find a web/UI button inside `hwnd` via Windows UI Automation and invoke it.

        Accepts English and Portuguese labels in `names`. Retries while WebView2
        enables its accessibility tree on first access.
        """
        ps_names = ",".join(_ps_quote(n) for n in names)
        ps_types = ",".join(_ps_quote(t) for t in control_types)
        script = f"""
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$hwnd = [IntPtr]{int(hwnd)}
$root = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd)
if (-not $root) {{ Write-Output 'NO_ROOT'; exit 1 }}
$names = @({ps_names})
$types = @({ps_types})
$all = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
foreach ($el in $all) {{
    $n = $el.Current.Name
    if (-not $n) {{ continue }}
    $ct = $el.Current.ControlType.ProgrammaticName -replace '^ControlType\\.', ''
    if ($types -notcontains $ct) {{ continue }}
    foreach ($want in $names) {{
        if ($n.Trim().ToLower() -eq $want.Trim().ToLower()) {{
            $p = $null
            if ($el.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern, [ref]$p)) {{
                $p.Invoke()
                Write-Output ('INVOKED:' + $n)
                exit 0
            }}
            $tp = $null
            if ($el.TryGetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern, [ref]$tp)) {{
                $tp.Toggle()
                Write-Output ('TOGGLED:' + $n)
                exit 0
            }}
        }}
    }}
}}
Write-Output 'NOT_FOUND'
exit 1
"""
        deadline = time.time() + timeout
        last_out = ""
        while time.time() < deadline:
            try:
                proc = subprocess.run(
                    ["powershell", "-NoProfile", "-Command", script],
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                last_out = (proc.stdout or proc.stderr or "").strip()
                if proc.returncode == 0 and (
                    last_out.startswith("INVOKED:") or last_out.startswith("TOGGLED:")
                ):
                    return last_out
            except Exception as exc:
                last_out = repr(exc)
            time.sleep(0.35)
        return None

    def uia_exists(hwnd, names, timeout=4.0, control_types=("Button",)):
        """Return True if a control matching any label in `names` is visible via UIA."""
        ps_names = ",".join(_ps_quote(n) for n in names)
        ps_types = ",".join(_ps_quote(t) for t in control_types)
        script = f"""
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$hwnd = [IntPtr]{int(hwnd)}
$root = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd)
if (-not $root) {{ exit 1 }}
$names = @({ps_names})
$types = @({ps_types})
$all = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
foreach ($el in $all) {{
    $n = $el.Current.Name
    if (-not $n) {{ continue }}
    $ct = $el.Current.ControlType.ProgrammaticName -replace '^ControlType\\.', ''
    if ($types -notcontains $ct) {{ continue }}
    foreach ($want in $names) {{
        if ($n.Trim().ToLower() -eq $want.Trim().ToLower()) {{
            Write-Output ('FOUND:' + $n)
            exit 0
        }}
    }}
}}
exit 1
"""
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                proc = subprocess.run(
                    ["powershell", "-NoProfile", "-Command", script],
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                if proc.returncode == 0 and "FOUND:" in (proc.stdout or ""):
                    return True
            except Exception:
                pass
            time.sleep(0.3)
        return False

    def uia_find_rect(hwnd, names, timeout=8.0, control_types=("Button",)):
        """Return `(cx, cy, name, toggle_state)` for the matching UIA element, or None."""
        ps_names = ",".join(_ps_quote(n) for n in names)
        ps_types = ",".join(_ps_quote(t) for t in control_types)
        script = f"""
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$hwnd = [IntPtr]{int(hwnd)}
$root = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd)
if (-not $root) {{ exit 1 }}
$names = @({ps_names})
$types = @({ps_types})
$all = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
foreach ($el in $all) {{
    $n = $el.Current.Name
    if (-not $n) {{ continue }}
    $ct = $el.Current.ControlType.ProgrammaticName -replace '^ControlType\\.', ''
    if ($types -notcontains $ct) {{ continue }}
    foreach ($want in $names) {{
        if ($n.Trim().ToLower() -eq $want.Trim().ToLower()) {{
            $r = $el.Current.BoundingRectangle
            if ($r.Width -le 0 -or $r.Height -le 0) {{ continue }}
            $ts = 'unknown'
            $tp = $null
            if ($el.TryGetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern, [ref]$tp)) {{
                $ts = $tp.Current.ToggleState.ToString()
            }}
            $cx = [int]($r.Left + $r.Width / 2)
            $cy = [int]($r.Top + $r.Height / 2)
            Write-Output ($cx.ToString() + '|' + $cy.ToString() + '|' + $ts + '|' + $n)
            exit 0
        }}
    }}
}}
exit 1
"""
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                proc = subprocess.run(
                    ["powershell", "-NoProfile", "-Command", script],
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                out = (proc.stdout or "").strip()
                if proc.returncode == 0 and "|" in out:
                    parts = out.split("|", 3)
                    return (int(parts[0]), int(parts[1]), parts[3], parts[2])
            except Exception:
                pass
            time.sleep(0.3)
        return None

    def uia_click_button(hwnd, names, timeout=8.0, control_types=("Button",)):
        """Find a button's screen rectangle via UIA and perform a real mouse click."""
        found = uia_find_rect(hwnd, names, timeout=timeout, control_types=control_types)
        if not found:
            return None
        cx, cy, name, _ = found
        click_screen(cx, cy)
        return f"CLICKED:{name}@{cx},{cy}"

    def uia_read_text(hwnd, names, timeout=4.0, control_types=("Edit",)):
        """Read ValuePattern value of a matching UIA Edit control."""
        ps_names = ",".join(_ps_quote(n) for n in names)
        ps_types = ",".join(_ps_quote(t) for t in control_types)
        script = f"""
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$hwnd = [IntPtr]{int(hwnd)}
$root = [System.Windows.Automation.AutomationElement]::FromHandle($hwnd)
if (-not $root) {{ exit 1 }}
$names = @({ps_names})
$types = @({ps_types})
$all = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
foreach ($el in $all) {{
    $n = $el.Current.Name
    if (-not $n) {{ continue }}
    $ct = $el.Current.ControlType.ProgrammaticName -replace '^ControlType\\.', ''
    if ($types -notcontains $ct) {{ continue }}
    foreach ($want in $names) {{
        if ($n.Trim().ToLower() -eq $want.Trim().ToLower()) {{
            $vp = $null
            if ($el.TryGetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern, [ref]$vp)) {{
                Write-Output $vp.Current.Value
                exit 0
            }}
        }}
    }}
}}
exit 1
"""
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                proc = subprocess.run(
                    ["powershell", "-NoProfile", "-Command", script],
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                if proc.returncode == 0:
                    return (proc.stdout or "").rstrip("\r\n")
            except Exception:
                pass
            time.sleep(0.25)
        return None

else:

    def get_real_appdata():
        return os.environ.get("APPDATA", "")

    def get_window_text(hwnd):
        raise RuntimeError("Windows only")

    def get_class_name(hwnd):
        raise RuntimeError("Windows only")

    def enum_windows_for_pid(pid, title_contains=None, visible_only=True):
        raise RuntimeError("Windows only")

    def enum_child_windows(parent_hwnd):
        raise RuntimeError("Windows only")

    def find_main_window(pid, timeout=20.0):
        raise RuntimeError("Windows only")

    def find_dialog_window(pid, title_substring, timeout=8.0):
        raise RuntimeError("Windows only")

    def press_dialog_button(dlg_hwnd, command_id, labels=()):
        raise RuntimeError("Windows only")

    def set_dialog_edit_text(dlg_hwnd, text):
        raise RuntimeError("Windows only")

    def focus_window(hwnd):
        raise RuntimeError("Windows only")

    def get_window_rect(hwnd):
        raise RuntimeError("Windows only")

    def capture_screen_png(path, hwnd=None):
        raise RuntimeError("Windows only")

    def send_key(vk, down=True):
        raise RuntimeError("Windows only")

    def press_combo(*vks):
        raise RuntimeError("Windows only")

    def send_unicode_text(text):
        raise RuntimeError("Windows only")

    def click_screen(x, y):
        raise RuntimeError("Windows only")

    def close_window(hwnd):
        raise RuntimeError("Windows only")

    def uia_find_and_invoke(hwnd, names, timeout=8.0, control_types=("Button",)):
        raise RuntimeError("Windows only")

    def uia_exists(hwnd, names, timeout=4.0, control_types=("Button",)):
        raise RuntimeError("Windows only")
