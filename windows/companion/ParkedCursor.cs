using System.Runtime.InteropServices;

namespace MwbBridgeCompanion;

/// Puts the Windows cursor back where it left for the bridge's machine.
/// Mouse Without Borders parks it at the top middle of the primary screen
/// while another machine has control, with no setting for it.
///
/// Just moving it isn't safe: PowerToys takes how far the mouse moved from
/// where it last saw the cursor, so the jump would be sent to the other
/// machine as a move. It looks at the cursor again after each move it sends,
/// though. So this moves the cursor in a mouse hook of its own, which being
/// newer runs before PowerToys': that one still gets the move measured from
/// the parked position, and then sees the new one.
sealed class ParkedCursor
{
    const int WH_MOUSE_LL = 14;
    const int WM_MOUSEMOVE = 0x0200;
    const uint LLMHF_INJECTED = 1;

    [StructLayout(LayoutKind.Sequential)]
    struct MSLLHOOKSTRUCT
    {
        public int X;
        public int Y;
        public uint MouseData;
        public uint Flags;
        public uint Time;
        public IntPtr ExtraInfo;
    }

    delegate IntPtr HookProc(int code, IntPtr wParam, IntPtr lParam);

    [DllImport("user32.dll", SetLastError = true)]
    static extern IntPtr SetWindowsHookEx(int id, HookProc proc, IntPtr module, uint thread);

    [DllImport("user32.dll", SetLastError = true)]
    static extern bool UnhookWindowsHookEx(IntPtr hook);

    [DllImport("user32.dll")]
    static extern IntPtr CallNextHookEx(IntPtr hook, int code, IntPtr wParam, IntPtr lParam);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr GetModuleHandle(string? name);

    [DllImport("user32.dll", SetLastError = true)]
    static extern bool SetCursorPos(int x, int y);

    // PowerToys settles in first: right after a switch it may click where
    // it parked the cursor, to take the focus, which moves it there again.
    static readonly TimeSpan Settle = TimeSpan.FromMilliseconds(400);

    readonly HookProc _proc; // kept alive for Windows
    readonly System.Windows.Forms.Timer _check = new() { Interval = 500 };
    IntPtr _hook;
    DateTime _since;
    Point _spot;

    /// The cursor is back (or can't be put back), so it may show again.
    public event Action? PutBack;

    public ParkedCursor()
    {
        _proc = OnMouse;
        _check.Tick += (_, _) =>
        {
            _check.Stop();
            if (Cursor.Position != _spot) Log.Write($"[cursor] It didn't stay at {_spot}: it's at {Cursor.Position} now.");
        };
    }

    /// Puts the cursor at `spot` once PowerToys has settled in and the mouse
    /// moves. The hook only stays until then, since every move waits for it.
    public void Start(Point spot)
    {
        Stop();
        _spot = spot;
        _since = DateTime.UtcNow;
        _hook = SetWindowsHookEx(WH_MOUSE_LL, _proc, GetModuleHandle(null), 0);
        if (_hook == IntPtr.Zero) Log.Write($"[cursor] Couldn't watch the mouse to put the cursor back: {Marshal.GetLastWin32Error()}");
    }

    public void Stop()
    {
        _check.Stop();
        Unhook();
    }

    void Unhook()
    {
        if (_hook != IntPtr.Zero) UnhookWindowsHookEx(_hook);
        _hook = IntPtr.Zero;
    }

    IntPtr OnMouse(int code, IntPtr wParam, IntPtr lParam)
    {
        // Only a real move: PowerToys passes injected ones over (its own
        // included) without looking at the cursor.
        var moved = code >= 0 && _hook != IntPtr.Zero && wParam == WM_MOUSEMOVE
            && (Marshal.PtrToStructure<MSLLHOOKSTRUCT>(lParam).Flags & LLMHF_INJECTED) == 0
            && DateTime.UtcNow - _since >= Settle && Move();
        var result = CallNextHookEx(_hook, code, wParam, lParam);
        if (moved)
        {
            Unhook();
            _check.Start();
            PutBack?.Invoke();
        }
        return result;
    }

    bool Move()
    {
        var parked = Cursor.Position;
        // Not where PowerToys leaves it: Windows may have control again.
        if (!CursorSpot.IsParked(parked, new Rectangle(Point.Empty, SystemInformation.PrimaryMonitorSize))) return false;
        if (SetCursorPos(_spot.X, _spot.Y)) Log.Write($"[cursor] Put the cursor back at {_spot}, from {parked}.");
        else Log.Write($"[cursor] Couldn't put the cursor back at {_spot}: {Marshal.GetLastWin32Error()}");
        return true;
    }
}
