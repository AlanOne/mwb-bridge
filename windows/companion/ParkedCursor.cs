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

    [StructLayout(LayoutKind.Sequential)]
    struct MOUSEMOVEPOINT
    {
        public int X;
        public int Y;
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

    [DllImport("user32.dll", SetLastError = true)]
    static extern int GetMouseMovePointsEx(uint size, ref MOUSEMOVEPOINT from, [Out] MOUSEMOVEPOINT[] points, int count, uint resolution);

    // PowerToys settles in first: it parks the cursor again on the first
    // move after a switch, and may click there to take the focus.
    static readonly TimeSpan Settle = TimeSpan.FromMilliseconds(400);
    const int MovesFirst = 2;

    readonly HookProc _proc; // kept alive for Windows
    IntPtr _hook;
    DateTime _since;
    int _moves;
    Point? _before; // where the cursor was when control left

    /// The cursor is back where it was, or can't be put back.
    public event Action? Done;

    public ParkedCursor() => _proc = OnMouse;

    /// Control went to the bridge's machine. The hook only stays until the
    /// cursor is moved, since every mouse move waits for it.
    public void Start()
    {
        Stop();
        _since = DateTime.UtcNow;
        _moves = 0;
        // Now: every move from here on pushes it further out of the history.
        var history = History(Cursor.Position).ToArray();
        _before = CursorHistory.BeforeParking(history, PrimaryScreen, SystemInformation.VirtualScreen);
        if (_before == null)
        {
            Log.Write($"[cursor] Windows doesn't say where the cursor was before it was parked, leaving it there (its last positions: {string.Join(" ", history.Take(8).Select(p => $"{p.X},{p.Y}"))}).");
            Done?.Invoke();
            return;
        }
        _hook = SetWindowsHookEx(WH_MOUSE_LL, _proc, GetModuleHandle(null), 0);
        if (_hook != IntPtr.Zero) return;
        Log.Write($"[cursor] Couldn't watch the mouse to put the cursor back: {Marshal.GetLastWin32Error()}");
        Done?.Invoke();
    }

    public void Stop()
    {
        if (_hook != IntPtr.Zero) UnhookWindowsHookEx(_hook);
        _hook = IntPtr.Zero;
    }

    IntPtr OnMouse(int code, IntPtr wParam, IntPtr lParam)
    {
        var done = false;
        // Only a real move: PowerToys passes injected ones over (its own
        // included) without looking at the cursor.
        if (code >= 0 && _hook != IntPtr.Zero && wParam == WM_MOUSEMOVE
            && (Marshal.PtrToStructure<MSLLHOOKSTRUCT>(lParam).Flags & LLMHF_INJECTED) == 0
            && ++_moves > MovesFirst && DateTime.UtcNow - _since >= Settle)
        {
            PutBack();
            done = true;
        }
        var result = CallNextHookEx(_hook, code, wParam, lParam);
        if (done)
        {
            Stop();
            Done?.Invoke();
        }
        return result;
    }

    static Rectangle PrimaryScreen => new(Point.Empty, SystemInformation.PrimaryMonitorSize);

    void PutBack()
    {
        var parked = Cursor.Position;
        // Not where PowerToys leaves it: Windows may have control again.
        if (_before is not Point before || !CursorHistory.IsParked(parked, PrimaryScreen)) return;
        if (SetCursorPos(before.X, before.Y)) Log.Write($"[cursor] Put the cursor back at {before}, from {parked}.");
        else Log.Write($"[cursor] Couldn't put the cursor back at {before}: {Marshal.GetLastWin32Error()}");
    }

    /// The cursor's last positions, newest first. `now`, where it is, only
    /// has to be one of them for Windows to answer.
    static IEnumerable<Point> History(Point now)
    {
        var from = new MOUSEMOVEPOINT { X = now.X & 0xFFFF, Y = now.Y & 0xFFFF };
        var points = new MOUSEMOVEPOINT[64]; // all Windows keeps
        var count = GetMouseMovePointsEx((uint)Marshal.SizeOf<MOUSEMOVEPOINT>(), ref from, points, points.Length, 1 /* GMMP_USE_DISPLAY_POINTS */);
        return points.Take(Math.Max(count, 0)).Select(p => CursorHistory.Unpack(p.X, p.Y));
    }
}
