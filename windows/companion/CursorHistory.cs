using System.Drawing;

namespace MwbBridgeCompanion;

/// Works out where the cursor was before Mouse Without Borders parked it
/// (see ParkedCursor). No Windows dependencies, so the tests can check it on
/// any OS.
static class CursorHistory
{
    /// Whether `p` is where PowerToys parks the cursor while another machine
    /// has control (`Common.HideMouseCursor`): the middle of the primary
    /// screen, 4 pixels down with "hide mouse at screen edge" on, else
    /// halfway down. Its own injected moves there can be off by a pixel.
    public static bool IsParked(Point p, Rectangle primary) => NearParked(p, primary, 2);

    static bool NearParked(Point p, Rectangle primary, int by) =>
        Math.Abs(p.X - (primary.Left + primary.Width / 2)) <= by
        && (Math.Abs(p.Y - 4) <= by || Math.Abs(p.Y - (primary.Top + primary.Height / 2)) <= by);

    // More than the mouse moves between two of its reports.
    const int OneMove = 200;

    /// The latest of the cursor's positions (newest first) from before it
    /// was parked, kept on the desktop: a move that ran into an edge can be
    /// recorded past it. Null if there's none. Moves that PowerToys passed
    /// to the other machine are in there too, each measured from the parked
    /// position (live-found 2026-12-29), so everything around it is skipped.
    public static Point? BeforeParking(IEnumerable<Point> newestFirst, Rectangle primary, Rectangle desktop)
    {
        foreach (var p in newestFirst)
        {
            if (NearParked(p, primary, OneMove)) continue;
            return new Point(Math.Clamp(p.X, desktop.Left, desktop.Right - 1), Math.Clamp(p.Y, desktop.Top, desktop.Bottom - 1));
        }
        return null;
    }

    /// Windows' mouse history holds the low 16 bits of each coordinate,
    /// which are negative on a screen left of or above the primary one.
    public static Point Unpack(int x, int y) => new(unchecked((short)x), unchecked((short)y));
}
