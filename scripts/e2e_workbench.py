"""
Skydive Real Interactive Native Win32 Desktop Test App
------------------------------------------------------
A native Windows Win32 GUI app (1280x720 at screen origin 0,0) for true
closed-loop end-to-end computer-use testing (works both with physical
SendInput on an interactive desktop AND with PrintWindow + PostMessageW
inside an isolated desktop):
  1. Click [1] GENERATE CODE -> dynamically reveals a fresh random code (e.g. SKY-7492)
  2. Click the large white text input box & type that exact dynamic code
  3. Click [2] SUBMIT -> verifies typed code == dynamic code, turns status banner
     green 'VERIFIED PASSED! (SKY-XXXX)', and writes verifiable JSON proof to
     scripts/skydive_e2e_proof.json.
"""

import ctypes
import ctypes.wintypes as wt
import json
import os
import random
import time

try:
    ctypes.windll.shcore.SetProcessDpiAwareness(2)
except Exception:
    try:
        ctypes.windll.user32.SetProcessDPIAware()
    except Exception:
        pass

PROOF_PATH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "skydive_e2e_proof.json")
WINDOW_TITLE = "Skydive E2E Verification Workbench"

u = ctypes.windll.user32
g = ctypes.windll.gdi32
k = ctypes.windll.kernel32

u.DefWindowProcW.argtypes = [wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM]
u.DefWindowProcW.restype = ctypes.c_ssize_t
k.GetModuleHandleW.argtypes = [wt.LPCWSTR]
k.GetModuleHandleW.restype = wt.HMODULE
g.CreateSolidBrush.argtypes = [wt.COLORREF]
g.CreateSolidBrush.restype = wt.HBRUSH
g.CreateFontW.argtypes = [
    ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
    wt.DWORD, wt.DWORD, wt.DWORD, wt.DWORD, wt.DWORD, wt.DWORD, wt.DWORD, wt.DWORD, wt.LPCWSTR,
]
g.CreateFontW.restype = wt.HFONT
g.SelectObject.argtypes = [wt.HDC, wt.HGDIOBJ]
g.SelectObject.restype = wt.HGDIOBJ
g.SetBkMode.argtypes = [wt.HDC, ctypes.c_int]
g.SetTextColor.argtypes = [wt.HDC, wt.COLORREF]
g.SetBkColor.argtypes = [wt.HDC, wt.COLORREF]
u.FillRect.argtypes = [wt.HDC, ctypes.POINTER(wt.RECT), wt.HBRUSH]
u.DrawTextW.argtypes = [wt.HDC, wt.LPCWSTR, ctypes.c_int, ctypes.POINTER(wt.RECT), wt.UINT]
u.BeginPaint.argtypes = [wt.HWND, ctypes.c_void_p]
u.BeginPaint.restype = wt.HDC
u.EndPaint.argtypes = [wt.HWND, ctypes.c_void_p]
u.InvalidateRect.argtypes = [wt.HWND, ctypes.c_void_p, wt.BOOL]
u.CreateWindowExW.argtypes = [
    wt.DWORD, wt.LPCWSTR, wt.LPCWSTR, wt.DWORD,
    ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_int,
    wt.HWND, wt.HMENU, wt.HINSTANCE, wt.LPVOID,
]
u.CreateWindowExW.restype = wt.HWND
u.ShowWindow.argtypes = [wt.HWND, ctypes.c_int]
u.UpdateWindow.argtypes = [wt.HWND]
u.SendMessageW.argtypes = [wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM]
u.SendMessageW.restype = ctypes.c_ssize_t
u.GetWindowTextW.argtypes = [wt.HWND, wt.LPWSTR, ctypes.c_int]
u.SetTimer.argtypes = [wt.HWND, ctypes.c_size_t, wt.UINT, ctypes.c_void_p]
u.DestroyWindow.argtypes = [wt.HWND]

WNDPROC = ctypes.WINFUNCTYPE(ctypes.c_ssize_t, wt.HWND, wt.UINT, wt.WPARAM, wt.LPARAM)


class WNDCLASSW(ctypes.Structure):
    _fields_ = [
        ("style", wt.UINT), ("lpfnWndProc", WNDPROC), ("cbClsExtra", ctypes.c_int),
        ("cbWndExtra", ctypes.c_int), ("hInstance", wt.HINSTANCE), ("hIcon", wt.HANDLE),
        ("hCursor", wt.HANDLE), ("hbrBackground", wt.HBRUSH),
        ("lpszMenuName", wt.LPCWSTR), ("lpszClassName", wt.LPCWSTR),
    ]


class PAINTSTRUCT(ctypes.Structure):
    _fields_ = [
        ("hdc", wt.HDC), ("fErase", wt.BOOL), ("rcPaint", wt.RECT),
        ("fRestore", wt.BOOL), ("fIncUpdate", wt.BOOL), ("rgbReserved", ctypes.c_byte * 32),
    ]


def rgb(r: int, gr: int, b: int) -> int:
    return (b << 16) | (gr << 8) | r


class SkydiveWin32App:
    ID_BTN_GEN = 101
    ID_EDIT_CODE = 102
    ID_BTN_SUBMIT = 103
    ID_TIMER_EXIT = 201

    def __init__(self) -> None:
        self.secret_code: str | None = None
        self.verified: bool = False
        self.status_text: str = "STATUS: WAITING FOR STEP 1 (CLICK GENERATE CODE)"
        self.status_bg: int = rgb(51, 65, 85)
        self.status_fg: int = rgb(226, 232, 240)
        self.events: list[dict] = []
        self.hwnd = None
        self.edit_hwnd = None

        if os.path.exists(PROOF_PATH):
            try:
                os.remove(PROOF_PATH)
            except OSError:
                pass

        # Brushes & Fonts
        self.br_bg = g.CreateSolidBrush(rgb(15, 23, 42))
        self.br_card = g.CreateSolidBrush(rgb(30, 41, 59))
        self.br_code_idle = g.CreateSolidBrush(rgb(15, 23, 42))
        self.br_code_ready = g.CreateSolidBrush(rgb(255, 255, 255))
        self.br_white = g.CreateSolidBrush(rgb(255, 255, 255))
        self.br_blue = g.CreateSolidBrush(rgb(37, 99, 235))
        self.br_green = g.CreateSolidBrush(rgb(22, 163, 74))

        self.f_title = g.CreateFontW(-40, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 5, 0, "Segoe UI")
        self.f_sub = g.CreateFontW(-22, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, "Segoe UI")
        self.f_btn = g.CreateFontW(-30, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 5, 0, "Segoe UI")
        self.f_code = g.CreateFontW(-42, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 5, 0, "Consolas")
        self.f_edit = g.CreateFontW(-44, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 5, 0, "Consolas")
        self.f_status = g.CreateFontW(-34, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 5, 0, "Segoe UI")

    def _get_typed(self) -> str:
        buf = ctypes.create_unicode_buffer(128)
        u.GetWindowTextW(self.edit_hwnd, buf, 128)
        return buf.value.strip()

    def _write_proof(self) -> None:
        payload = {
            "secret_code": self.secret_code,
            "typed_value": self._get_typed(),
            "verified": self.verified,
            "updated_at": round(time.time(), 3),
            "events": self.events,
        }
        with open(PROOF_PATH, "w", encoding="utf-8") as f:
            json.dump(payload, f, indent=2, ensure_ascii=False)

    def _on_generate(self) -> None:
        if self.secret_code is None:
            self.secret_code = f"SKY-{random.randint(1000, 9999)}"
        self.status_text = f"CODE GENERATED: {self.secret_code}  -  TYPE IT IN WHITE BOX & CLICK SUBMIT"
        self.status_bg = rgb(253, 224, 71)
        self.status_fg = rgb(15, 23, 42)
        self.events.append({"t": round(time.time(), 3), "event": "generate_clicked", "code": self.secret_code})
        self._write_proof()
        u.InvalidateRect(self.hwnd, None, True)
        u.UpdateWindow(self.hwnd)

    def _on_submit(self) -> None:
        typed = self._get_typed().upper()
        self.events.append({"t": round(time.time(), 3), "event": "submit_clicked", "typed": typed})
        if self.secret_code and typed == self.secret_code:
            self.verified = True
            self.status_text = f"VERIFIED PASSED! ({self.secret_code})"
            self.status_bg = rgb(22, 163, 74)
            self.status_fg = rgb(255, 255, 255)
        else:
            self.status_text = f"MISMATCH: EXPECTED {self.secret_code}, GOT '{typed}'"
            self.status_bg = rgb(220, 38, 38)
            self.status_fg = rgb(255, 255, 255)
        self._write_proof()
        u.InvalidateRect(self.hwnd, None, True)
        u.UpdateWindow(self.hwnd)

    def _paint(self, hwnd) -> None:
        ps = PAINTSTRUCT()
        hdc = u.BeginPaint(hwnd, ctypes.byref(ps))
        g.SetBkMode(hdc, 1)  # TRANSPARENT

        # Full background
        rc_full = wt.RECT(0, 0, 1280, 720)
        u.FillRect(hdc, ctypes.byref(rc_full), self.br_bg)

        # Header
        g.SelectObject(hdc, self.f_title)
        g.SetTextColor(hdc, rgb(248, 250, 252))
        rc = wt.RECT(70, 28, 1210, 82)
        u.DrawTextW(hdc, "SKYDIVE REAL END-TO-END COMPUTER-USE TEST", -1, ctypes.byref(rc), 0x0020)

        g.SelectObject(hdc, self.f_sub)
        g.SetTextColor(hdc, rgb(148, 163, 184))
        rc = wt.RECT(70, 88, 1210, 128)
        u.DrawTextW(hdc, "Step 1: Click [1] GENERATE CODE   ->   Step 2: Type code in white box   ->   Step 3: Click [2] SUBMIT", -1, ctypes.byref(rc), 0x0020)

        # Card
        rc_card = wt.RECT(70, 145, 1210, 665)
        u.FillRect(hdc, ctypes.byref(rc_card), self.br_card)

        # Code display panel (right of GENERATE CODE button)
        rc_code = wt.RECT(520, 190, 1150, 280)
        u.FillRect(hdc, ctypes.byref(rc_code), self.br_code_ready if self.secret_code else self.br_code_idle)
        g.SelectObject(hdc, self.f_code)
        if self.secret_code:
            g.SetTextColor(hdc, rgb(220, 38, 38))
            code_txt = f"CODE: {self.secret_code}"
        else:
            g.SetTextColor(hdc, rgb(251, 191, 36))
            code_txt = "CODE: (CLICK LEFT BUTTON)"
        u.DrawTextW(hdc, code_txt, -1, ctypes.byref(rc_code), 0x0001 | 0x0004 | 0x0020)  # DT_CENTER|DT_VCENTER|DT_SINGLELINE

        # Label above input box
        g.SelectObject(hdc, self.f_sub)
        g.SetTextColor(hdc, rgb(226, 232, 240))
        rc_lbl = wt.RECT(130, 320, 1150, 360)
        u.DrawTextW(hdc, "Step 2 - Click inside the large white input box below and type the exact code:", -1, ctypes.byref(rc_lbl), 0x0020)

        # Status banner
        rc_st = wt.RECT(130, 515, 1150, 625)
        br_st = g.CreateSolidBrush(self.status_bg)
        u.FillRect(hdc, ctypes.byref(rc_st), br_st)
        g.DeleteObject(br_st)
        g.SelectObject(hdc, self.f_status)
        g.SetTextColor(hdc, self.status_fg)
        u.DrawTextW(hdc, self.status_text, -1, ctypes.byref(rc_st), 0x0001 | 0x0004 | 0x0020)

        u.EndPaint(hwnd, ctypes.byref(ps))

    def _wndproc(self, hwnd, msg, wp, lp):
        if msg == 0x000F:  # WM_PAINT
            self._paint(hwnd)
            return 0
        elif msg == 0x0111:  # WM_COMMAND
            cid = wp & 0xFFFF
            notif = (wp >> 16) & 0xFFFF
            if cid == self.ID_BTN_GEN and notif == 0:
                self._on_generate()
                return 0
            elif cid == self.ID_BTN_SUBMIT and notif == 0:
                self._on_submit()
                return 0
            elif cid == self.ID_EDIT_CODE and notif == 0x0300:  # EN_CHANGE
                self.events.append({"t": round(time.time(), 3), "event": "edit_change", "value": self._get_typed()})
                return 0
        elif msg == 0x002B:  # WM_DRAWITEM (owner-drawn crisp colored buttons!)
            class DRAWITEMSTRUCT(ctypes.Structure):
                _fields_ = [
                    ("CtlType", wt.UINT), ("CtlID", wt.UINT), ("itemID", wt.UINT),
                    ("itemAction", wt.UINT), ("itemState", wt.UINT), ("hwndItem", wt.HWND),
                    ("hDC", wt.HDC), ("rcItem", wt.RECT), ("itemData", ctypes.c_size_t),
                ]
            dis = ctypes.cast(lp, ctypes.POINTER(DRAWITEMSTRUCT)).contents
            br = self.br_blue if dis.CtlID == self.ID_BTN_GEN else self.br_green
            txt = "[1] GENERATE CODE" if dis.CtlID == self.ID_BTN_GEN else "[2] SUBMIT"
            u.FillRect(dis.hDC, ctypes.byref(dis.rcItem), br)
            g.SetBkMode(dis.hDC, 1)
            g.SetTextColor(dis.hDC, rgb(255, 255, 255))
            g.SelectObject(dis.hDC, self.f_btn)
            u.DrawTextW(dis.hDC, txt, -1, ctypes.byref(dis.rcItem), 0x0001 | 0x0004 | 0x0020)
            return 1
        elif msg == 0x0113 and wp == self.ID_TIMER_EXIT:  # WM_TIMER
            u.DestroyWindow(hwnd)
            return 0
        elif msg == 0x0002:  # WM_DESTROY
            u.PostQuitMessage(0)
            return 0
        return u.DefWindowProcW(hwnd, msg, wp, lp)

    def run(self) -> None:
        hinst = k.GetModuleHandleW(None)
        self._wp_ref = WNDPROC(self._wndproc)
        wc = WNDCLASSW()
        wc.style = 0x0003  # CS_HREDRAW | CS_VREDRAW
        wc.lpfnWndProc = self._wp_ref
        wc.hInstance = hinst
        wc.lpszClassName = "SkydiveE2EWorkbenchClass"
        wc.hbrBackground = self.br_bg
        u.RegisterClassW(ctypes.byref(wc))

        WS_POPUP = 0x80000000
        WS_VISIBLE = 0x10000000
        WS_CHILD = 0x40000000
        WS_BORDER = 0x00800000
        BS_OWNERDRAW = 0x0000000B
        ES_CENTER = 0x0001
        ES_AUTOHSCROLL = 0x0080

        self.hwnd = u.CreateWindowExW(
            0x00000008,  # WS_EX_TOPMOST
            "SkydiveE2EWorkbenchClass",
            WINDOW_TITLE,
            WS_POPUP | WS_VISIBLE,
            0, 0, 1280, 720,
            0, 0, hinst, 0,
        )
        btn_gen = u.CreateWindowExW(
            0, "BUTTON", "[1] GENERATE CODE",
            WS_CHILD | WS_VISIBLE | BS_OWNERDRAW,
            130, 190, 360, 90,
            self.hwnd, self.ID_BTN_GEN, hinst, 0,
        )
        self.edit_hwnd = u.CreateWindowExW(
            0, "EDIT", "",
            WS_CHILD | WS_VISIBLE | WS_BORDER | ES_CENTER | ES_AUTOHSCROLL,
            130, 370, 620, 95,
            self.hwnd, self.ID_EDIT_CODE, hinst, 0,
        )
        btn_sub = u.CreateWindowExW(
            0, "BUTTON", "[2] SUBMIT",
            WS_CHILD | WS_VISIBLE | BS_OWNERDRAW,
            790, 370, 360, 95,
            self.hwnd, self.ID_BTN_SUBMIT, hinst, 0,
        )
        WM_SETFONT = 0x0030
        u.SendMessageW(btn_gen, WM_SETFONT, self.f_btn, 1)
        u.SendMessageW(self.edit_hwnd, WM_SETFONT, self.f_edit, 1)
        u.SendMessageW(btn_sub, WM_SETFONT, self.f_btn, 1)

        u.ShowWindow(self.hwnd, 5)
        u.UpdateWindow(self.hwnd)
        u.SetTimer(self.hwnd, self.ID_TIMER_EXIT, 120_000, None)

        msg = wt.MSG()
        while u.GetMessageW(ctypes.byref(msg), 0, 0, 0) > 0:
            u.TranslateMessage(ctypes.byref(msg))
            u.DispatchMessageW(ctypes.byref(msg))


if __name__ == "__main__":
    SkydiveWin32App().run()
