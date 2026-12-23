namespace MwbBridgeCompanion;

/// One file transfer with the bridge, as `Transfers` tracks it.
sealed class Transfer
{
    public ulong Id { get; }
    public bool Sending { get; }
    public long Total { get; }
    public DateTime Started { get; } = DateTime.UtcNow;
    long _done;
    public long Done => Interlocked.Read(ref _done);
    public volatile bool Cancelled;
    /// Cuts its data connection.
    public Action Abort { get; }
    /// The bridge it's with.
    public string Peer { get; }

    public Transfer(ulong id, bool sending, long total, Action abort, string peer)
    {
        Peer = peer;
        Id = id;
        Sending = sending;
        Total = total;
        Abort = abort;
    }

    public void Add(long n) => Interlocked.Add(ref _done, n);
}

/// The transfers going on, for the tray's progress and "Cancel transfer".
/// Mirrors `Transfers` in daemon/protocol/src/companion.rs.
static class Transfers
{
    static readonly object Lock = new();
    // Several can have the same id: files copied here go to every bridge.
    static readonly List<Transfer> Active = new();
    // Offers cancelled lately, so a transfer of one that only starts
    // afterwards is refused, and by which bridge (null: here, for all of
    // them). The last few are kept.
    static readonly LinkedList<(ulong Id, string? Peer)> Cancelled = new();
    const int RememberedCancels = 64;
    /// Transfers that finish this quickly are never shown.
    public static readonly TimeSpan ShowAfter = TimeSpan.FromSeconds(1);

    /// Starts tracking offer `id`'s transfer with bridge `peer`; null if it
    /// was cancelled already. `abort` cuts its connection on a cancel.
    public static Transfer? Begin(ulong id, bool sending, long total, Action abort, string peer)
    {
        lock (Lock)
        {
            if (Cancelled.Any(c => c.Id == id && Same(c.Peer, peer))) return null;
            var t = new Transfer(id, sending, total, abort, peer);
            Active.Add(t);
            return t;
        }
    }

    public static void End(Transfer t)
    {
        lock (Lock)
        {
            Active.Remove(t);
        }
    }

    /// Cancels offer `id`: a running transfer of it is cut, one that hasn't
    /// started is refused when it does. Only bridge `peer`'s, if one is
    /// named: it doesn't speak for the others. Whether one was running.
    public static bool Cancel(ulong id, string? peer = null)
    {
        Transfer[] cut;
        lock (Lock)
        {
            if (!Cancelled.Contains((id, peer)))
            {
                if (Cancelled.Count == RememberedCancels) Cancelled.RemoveFirst();
                Cancelled.AddLast((id, peer));
            }
            cut = Active.Where(t => t.Id == id && Same(peer, t.Peer)).ToArray();
            foreach (var t in cut) t.Cancelled = true;
        }
        foreach (var t in cut)
        {
            try { t.Abort(); } catch (Exception e) { Log.Write($"Cutting transfer {id} failed: {e.Message}"); }
        }
        return cut.Length > 0;
    }

    /// Whether a cancel by `by` (null: for all) is about bridge `peer`.
    static bool Same(string? by, string peer) => by == null || string.Equals(by, peer, StringComparison.OrdinalIgnoreCase);

    public static bool WasCancelled(ulong id)
    {
        lock (Lock) return Cancelled.Any(c => c.Id == id);
    }

    public static Transfer[] Snapshot()
    {
        lock (Lock) return Active.OrderBy(t => t.Started).ThenBy(t => t.Id).ToArray();
    }

    /// One line about the transfers that have run for a second or more,
    /// with the bridge's machine called `peer`, and the overall percentage;
    /// null while there are none. As `progress_line` on the bridge.
    public static (string Line, int Percent)? ProgressLine(IReadOnlyList<(bool Sending, long Done, long Total, TimeSpan RunningFor)> list, string peer)
    {
        var shown = list.Where(t => t.RunningFor >= ShowAfter).ToList();
        if (shown.Count == 0) return null;
        long done = shown.Sum(t => t.Done), total = shown.Sum(t => t.Total);
        var pct = Percent(done, total);
        var sending = shown.Count(t => t.Sending);
        var n = shown.Count;
        var what = (n, sending) switch
        {
            (1, 1) => $"Sending to {peer}",
            (1, _) => $"Receiving from {peer}",
            _ when sending == n => $"Sending {n} transfers to {peer}",
            (_, 0) => $"Receiving {n} transfers from {peer}",
            _ => $"{n} transfers with {peer}",
        };
        return ($"{what}: {FormatSize(done)} of {FormatSize(total)} ({pct}%)", pct);
    }

    public static (string Line, int Percent)? ProgressLine(string peer)
    {
        var now = DateTime.UtcNow;
        return ProgressLine(Snapshot().Select(t => (t.Sending, t.Done, t.Total, now - t.Started)).ToList(), peer);
    }

    public static int Percent(long done, long total) =>
        total <= 0 ? (done == 0 ? 0 : 100) : (int)(Math.Min(done, total) * 100 / total);

    /// KB, MB or GB, as the bridge's `format_size`.
    public static string FormatSize(long bytes)
    {
        const double KB = 1024, MB = KB * 1024, GB = MB * 1024;
        double b = bytes;
        if (b < MB) return $"{Math.Ceiling(b / KB):0} KB";
        if (b < 10 * MB) return (b / MB).ToString("0.0", System.Globalization.CultureInfo.InvariantCulture) + " MB";
        if (b < GB) return $"{Math.Round(b / MB):0} MB";
        return (b / GB).ToString("0.0", System.Globalization.CultureInfo.InvariantCulture) + " GB";
    }
}
