using System.Runtime.InteropServices;

namespace MwbBridgeCompanion;

/// Notices the left button being let go while Windows itself doesn't know
/// it was down: a drag that started on the Mac was pressed there, so Windows
/// only ever sees the release. Raw input reports it wherever the cursor is
/// and doesn't slow the mouse down, as a hook would.
sealed class ReleaseWatch : NativeWindow
{
    const int WM_INPUT = 0x00FF;
    const uint RIDEV_REMOVE = 0x1;
    const uint RIDEV_INPUTSINK = 0x100;
    const uint RID_INPUT = 0x10000003;
    const uint RIM_TYPEMOUSE = 0;
    const ushort RI_MOUSE_LEFT_BUTTON_UP = 0x0002;

    [StructLayout(LayoutKind.Sequential)]
    struct RAWINPUTDEVICE
    {
        public ushort UsagePage;
        public ushort Usage;
        public uint Flags;
        public IntPtr Target;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct RAWINPUTHEADER
    {
        public uint Type;
        public uint Size;
        public IntPtr Device;
        public IntPtr WParam;
    }

    // RAWMOUSE, whose button fields are a union with a uint (hence at 4).
    [StructLayout(LayoutKind.Explicit)]
    struct RAWMOUSE
    {
        [FieldOffset(0)] public ushort Flags;
        [FieldOffset(4)] public ushort ButtonFlags;
        [FieldOffset(6)] public ushort ButtonData;
        [FieldOffset(8)] public uint RawButtons;
        [FieldOffset(12)] public int LastX;
        [FieldOffset(16)] public int LastY;
        [FieldOffset(20)] public uint ExtraInformation;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct RAWINPUT
    {
        public RAWINPUTHEADER Header;
        public RAWMOUSE Mouse;
    }

    [DllImport("user32.dll", SetLastError = true)]
    static extern bool RegisterRawInputDevices(RAWINPUTDEVICE[] devices, uint count, uint size);

    [DllImport("user32.dll", SetLastError = true)]
    static extern uint GetRawInputData(IntPtr input, uint command, out RAWINPUT data, ref uint size, uint headerSize);

    readonly System.Windows.Forms.Timer _giveUp = new() { Interval = 60_000 };
    bool _watching;
    int _ignore; // injected releases still to come
    DateTime _ignoreUntil;

    /// Whether the button was let go since `Start`.
    public bool Released { get; private set; }

    public ReleaseWatch()
    {
        CreateHandle(new CreateParams());
        _giveUp.Tick += (_, _) => Unregister();
    }

    /// Until `Stop` (which also forgets a release), or a minute has passed: every mouse move wakes the app
    /// meanwhile.
    public void Start()
    {
        Released = false;
        _ignore = 0;
        _giveUp.Stop();
        _giveUp.Start();
        if (!_watching) _watching = Register(RIDEV_INPUTSINK, Handle);
    }

    public void Stop()
    {
        Unregister();
        Released = false;
    }

    /// The app is about to inject a release of its own, which raw input
    /// reports like any other: the next one within half a second isn't the
    /// user's. (If theirs comes first, the injected one counts for it.)
    /// Two in a row are possible.
    public void IgnoreNext()
    {
        if (DateTime.UtcNow >= _ignoreUntil) _ignore = 0;
        _ignore++;
        _ignoreUntil = DateTime.UtcNow.AddMilliseconds(500);
    }

    void Unregister()
    {
        _giveUp.Stop();
        if (_watching) Register(RIDEV_REMOVE, IntPtr.Zero);
        _watching = false;
    }

    static bool Register(uint flags, IntPtr target)
    {
        // Usage page 1, usage 2: mice.
        var mouse = new RAWINPUTDEVICE { UsagePage = 1, Usage = 2, Flags = flags, Target = target };
        var ok = RegisterRawInputDevices(new[] { mouse }, 1, (uint)Marshal.SizeOf<RAWINPUTDEVICE>());
        if (!ok) Log.Write($"RegisterRawInputDevices failed: {Marshal.GetLastWin32Error()}");
        return ok;
    }

    protected override void WndProc(ref Message m)
    {
        if (m.Msg == WM_INPUT)
        {
            var size = (uint)Marshal.SizeOf<RAWINPUT>();
            var read = GetRawInputData(m.LParam, RID_INPUT, out var input, ref size, (uint)Marshal.SizeOf<RAWINPUTHEADER>());
            if (read != uint.MaxValue && input.Header.Type == RIM_TYPEMOUSE && (input.Mouse.ButtonFlags & RI_MOUSE_LEFT_BUTTON_UP) != 0)
            {
                if (_ignore > 0 && DateTime.UtcNow < _ignoreUntil) _ignore--;
                else Released = true;
            }
        }
        base.WndProc(ref m);
    }
}
