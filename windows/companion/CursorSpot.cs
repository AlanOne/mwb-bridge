using System.Drawing;

namespace MwbBridgeCompanion;

/// Where the cursor is while another machine has control, and where it goes
/// back to (see ParkedCursor). No Windows dependencies, so the tests can
/// check it on any OS.
static class CursorSpot
{
    /// Whether `p` is where PowerToys parks the cursor while another machine
    /// has control (`Common.HideMouseCursor`): the middle of the primary
    /// screen, 4 pixels down with "hide mouse at screen edge" on, else
    /// halfway down. Give or take one mouse move: with a real mouse, the
    /// cursor can be seen a move away from it (live-found 2026-12-29).
    public static bool IsParked(Point p, Rectangle primary) =>
        Math.Abs(p.X - (primary.Left + primary.Width / 2)) <= OneMove
        && (Math.Abs(p.Y - 4) <= OneMove || Math.Abs(p.Y - (primary.Top + primary.Height / 2)) <= OneMove);

    const int OneMove = 100;

    /// Whether a move to `to` was measured from where the cursor was parked
    /// rather than from `spot`, where it has been put since.
    public static bool MeasuredFromParked(Point to, Point parked, Point spot) => Distance(to, parked) < Distance(to, spot);

    static double Distance(Point a, Point b) => Math.Sqrt(Math.Pow(a.X - b.X, 2) + Math.Pow(a.Y - b.Y, 2));

    /// The spot on the whole desktop's edge that the bridge named, or null
    /// if it's an edge this app doesn't know.
    public static Point? LeftAt(LeftAtMsg left, Rectangle desktop)
    {
        var along = Math.Clamp(left.Along, 0, 1);
        var x = desktop.Left + (int)Math.Round(along * (desktop.Width - 1));
        var y = desktop.Top + (int)Math.Round(along * (desktop.Height - 1));
        return left.Edge switch
        {
            "left" => new Point(desktop.Left, y),
            "right" => new Point(desktop.Right - 1, y),
            "top" => new Point(x, desktop.Top),
            "bottom" => new Point(x, desktop.Bottom - 1),
            _ => null,
        };
    }
}
