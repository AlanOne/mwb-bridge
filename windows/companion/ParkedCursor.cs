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
/// the parked position, and then sees the new one. The moves right after can
/// still be measured from the parked position, if Windows was already
/// handling them: PowerToys would take one for a jump across the screen
/// (live-found 2026-12-29: it threw control back to Windows), so they're
/// dropped, a few pixels each.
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
    readonly System.Windows.Forms.Timer _check = new() { Interval = 2500 };
    // Moved in the middle of a real mouse's move that PowerToys swallows, the
    // cursor can still be drawn where it was (seen 2026-12-29, while Windows
    // said it was at its new place). Moving it a pixel and back outside of
    // one has it drawn again.
    readonly System.Windows.Forms.Timer _redraw = new() { Interval = 200 };
    IntPtr _hook;
    DateTime _since;
    Point _spot;
    Point? _parked; // where the cursor was put back from, once it was
    int _good;    // moves since, in a row, measured from the new spot
    int _dropped; // and ones that weren't
    // As many good ones say that no more of the others are on their way.
    const int GoodEnough = 5;
    // More than are ever on their way: something parked the cursor again,
    // and dropping on would freeze the mouse.
    const int TooMany = 20;

    /// The cursor is back, so it may show again.
    public event Action? PutBack;

    public ParkedCursor()
    {
        _proc = OnMouse;
        _redraw.Tick += (_, _) =>
        {
            _redraw.Stop();
            if (Cursor.Position != _spot) return;
            SetCursorPos(_spot.X + (_spot.X > 0 ? -1 : 1), _spot.Y);
            SetCursorPos(_spot.X, _spot.Y);
        };
        _check.Tick += (_, _) =>
        {
            _check.Stop();
            var now = Cursor.Position;
            Log.Write($"[cursor] {(now == _spot ? "It's still there" : $"It didn't stay, it's at {now}")}, {Native.DescribeCursor()}, over {Native.DescribeWindowAt(now)}.");
        };
    }

    /// Puts the cursor at `spot` once PowerToys has settled in and the mouse
    /// moves. The hook only stays until just after, since every move waits for
    /// it.
    public void Start(Point spot)
    {
        Stop();
        _spot = spot;
        _since = DateTime.UtcNow;
        _parked = null;
        _good = _dropped = 0;
        _hook = SetWindowsHookEx(WH_MOUSE_LL, _proc, GetModuleHandle(null), 0);
        if (_hook == IntPtr.Zero) Log.Write($"[cursor] Couldn't watch the mouse to put the cursor back: {Marshal.GetLastWin32Error()}");
    }

    public void Stop()
    {
        _check.Stop();
        _redraw.Stop();
        Unhook();
    }

    void Unhook()
    {
        if (_hook != IntPtr.Zero) UnhookWindowsHookEx(_hook);
        _hook = IntPtr.Zero;
    }

    IntPtr OnMouse(int code, IntPtr wParam, IntPtr lParam)
    {
        if (code < 0 || _hook == IntPtr.Zero || wParam != WM_MOUSEMOVE) return CallNextHookEx(_hook, code, wParam, lParam);
        var info = Marshal.PtrToStructure<MSLLHOOKSTRUCT>(lParam);
        // Only a real move: PowerToys passes injected ones over (its own
        // included) without looking at the cursor.
        if ((info.Flags & LLMHF_INJECTED) != 0) return CallNextHookEx(_hook, code, wParam, lParam);
        if (_parked is Point parked)
        {
            if (CursorSpot.MeasuredFromParked(new Point(info.X, info.Y), parked, _spot))
            {
                _good = 0;
                if (++_dropped <= TooMany) return 1; // as PowerToys does with every move it takes
                Unhook();
                Log.Write($"[cursor] Moves are still measured from {parked}, leaving the cursor to PowerToys.");
                return CallNextHookEx(_hook, code, wParam, lParam);
            }
            var last = ++_good >= GoodEnough;
            var passed = CallNextHookEx(_hook, code, wParam, lParam);
            if (last && _hook != IntPtr.Zero) // not already, by a move that came in meanwhile
            {
                Unhook();
                if (_dropped > 0) Log.Write($"[cursor] Dropped {_dropped} move(s) still measured from {parked}.");
            }
            return passed;
        }
        var moved = DateTime.UtcNow - _since >= Settle && Move();
        var result = CallNextHookEx(_hook, code, wParam, lParam);
        if (moved)
        {
            _check.Start();
            _redraw.Start();
            PutBack?.Invoke();
        }
        return result;
    }

    bool Move()
    {
        var at = Cursor.Position;
        // Not where PowerToys leaves it: Windows may have control again.
        if (!CursorSpot.IsParked(at, new Rectangle(Point.Empty, SystemInformation.PrimaryMonitorSize))) return false;
        if (!SetCursorPos(_spot.X, _spot.Y))
        {
            Log.Write($"[cursor] Couldn't put the cursor back at {_spot}: {Marshal.GetLastWin32Error()}");
            Unhook();
            return false;
        }
        Log.Write($"[cursor] Put the cursor back at {_spot}, from {at}.");
        _parked = at;
        return true;
    }
}
