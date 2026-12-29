using System.Net;
using System.Net.Sockets;

namespace MwbBridgeCompanion;

/// Accepts the bridges' connections: one long-lived control connection, for
/// the bridge that does drags, one like it per bridge that only does file
/// copies, plus a short data connection per file transfer.
sealed class Server
{
    readonly Config _config;
    readonly Coordinator _coordinator;
    readonly Action<string?> _status;
    readonly Action<string> _warn;
    // Bridges already warned about, so a reconnecting bridge doesn't warn
    // again each time.
    readonly HashSet<string> _warned = new(StringComparer.OrdinalIgnoreCase);
    FrameConnection? _control;
    string? _controlName;
    // Bridges that only do file copies, by name.
    readonly Dictionary<string, FrameConnection> _copying = new(StringComparer.OrdinalIgnoreCase);
    readonly object _controlLock = new();

    public Server(Config config, Coordinator coordinator, Action<string?> status, Action<string> warn)
    {
        _config = config;
        _coordinator = coordinator;
        _status = status;
        _warn = warn;
        coordinator.SendToBridge = Send;
        coordinator.BridgeConnected = () => { lock (_controlLock) return _control != null; };
    }

    public void Start()
    {
        var listener = new TcpListener(IPAddress.IPv6Any, _config.Port);
        listener.Server.DualMode = true;
        listener.Start();
        Log.Write($"Listening on port {_config.Port} for the bridge.");
        new Thread(() =>
        {
            while (true)
            {
                try
                {
                    var client = listener.AcceptTcpClient();
                    new Thread(() => Serve(client)) { IsBackground = true }.Start();
                }
                catch (Exception e)
                {
                    // One failed accept mustn't end the server.
                    Log.Write($"Accepting a connection failed: {e.Message}");
                    Thread.Sleep(200);
                }
            }
        }) { IsBackground = true }.Start();
    }

    static readonly TimeSpan HelloTimeout = TimeSpan.FromSeconds(10);
    static readonly TimeSpan ControlSendTimeout = TimeSpan.FromSeconds(2);
    // A transfer that stalls this long (a peer gone mid-file) is given up.
    static readonly TimeSpan DataTimeout = TimeSpan.FromSeconds(30);

    /// The same keepalive as the bridge's: probes after 15s of quiet, every
    /// 5s, giving up after 3.
    static void EnableKeepAlive(Socket socket)
    {
        try
        {
            socket.SetSocketOption(SocketOptionLevel.Socket, SocketOptionName.KeepAlive, true);
            socket.SetSocketOption(SocketOptionLevel.Tcp, SocketOptionName.TcpKeepAliveTime, 15);
            socket.SetSocketOption(SocketOptionLevel.Tcp, SocketOptionName.TcpKeepAliveInterval, 5);
            socket.SetSocketOption(SocketOptionLevel.Tcp, SocketOptionName.TcpKeepAliveRetryCount, 3);
        }
        catch (Exception e)
        {
            Log.Write($"Couldn't turn on keepalive: {e.Message}");
        }
    }

    /// Copies and cancels go to every bridge, the rest (drags) only to the
    /// one with the control connection. Whether any got it.
    bool Send(uint type, object message)
    {
        lock (_controlLock)
        {
            var sent = _control != null && SendTo(_control, type, message);
            if (type is Frames.ClipboardToMac or Frames.Cancel)
            {
                foreach (var conn in _copying.Values) sent |= SendTo(conn, type, message);
            }
            return sent;
        }
    }

    static bool SendTo(FrameConnection conn, uint type, object message)
    {
        try
        {
            conn.WriteJson(type, message);
            return true;
        }
        catch (ArgumentException e)
        {
            // Refused before any of it went out.
            Log.Write($"Not sent to the bridge: {e.Message}");
            return false;
        }
        catch (Exception e)
        {
            // Part of the message may have gone out, and nothing after
            // it could be decrypted: end the connection (its thread
            // cleans up), the bridge makes a new one.
            Log.Write($"Sending to the bridge failed, ending the connection: {e.Message}");
            conn.Dispose();
            return false;
        }
    }

    void Serve(TcpClient client)
    {
        var peer = client.Client.RemoteEndPoint;
        FrameConnection? conn = null;
        try
        {
            client.NoDelay = true;
            // Something that connects and then says nothing (or isn't the
            // bridge) mustn't hold a thread forever.
            client.ReceiveTimeout = client.SendTimeout = (int)HelloTimeout.TotalMilliseconds;
            conn = FrameConnection.Open(client, _config.SecurityKey ?? throw new IOException("no security key"));
            var hello = conn.ReadJson<HelloMsg>(Frames.Hello);
            if (hello.Version != Frames.Version)
            {
                Log.Write($"The bridge speaks companion protocol version {hello.Version}, this app {Frames.Version}: update {(hello.Version < Frames.Version ? "the bridge" : "this app")} so both come from the same version of the repo.");
            }
            if (hello.Role is "control" or "copies")
            {
                // Quiet for long stretches: no read timeout, but keepalive
                // notices a bridge that vanished (a Mac gone to sleep).
                client.ReceiveTimeout = 0;
                client.SendTimeout = (int)ControlSendTimeout.TotalMilliseconds;
                EnableKeepAlive(client.Client);
                if (hello.Role == "control") RunControl(conn, hello, peer);
                else RunCopies(conn, hello, peer);
            }
            else if (hello.Role == "data" && hello.Id is ulong id)
            {
                client.ReceiveTimeout = client.SendTimeout = (int)DataTimeout.TotalMilliseconds;
                RunData(conn, hello, id, client);
            }
        }
        catch (Exception e)
        {
            Log.Write($"Connection from {peer} ended: {e.Message}");
        }
        finally
        {
            conn?.Dispose();
            client.Dispose();
        }
    }

    void RunControl(FrameConnection conn, HelloMsg hello, EndPoint? peer)
    {
        lock (_controlLock)
        {
            _control?.Dispose(); // a reconnect replaces the old connection
            _control = conn;
            _controlName = hello.Name;
        }
        Log.Write($"Bridge {hello.Name} connected from {peer}.");
        ShowBridges();
        WarnAboutSetup(hello);
        try
        {
            while (true)
            {
                var (type, body) = conn.ReadFrame();
                switch (type)
                {
                    case Frames.Active:
                        _coordinator.Post(_coordinator.OnActive);
                        break;
                    case Frames.LeftAt:
                        var left = FrameConnection.Parse<LeftAtMsg>(body);
                        _coordinator.Post(() => _coordinator.OnLeftAt(left));
                        break;
                    case Frames.Inactive:
                        var inactive = FrameConnection.Parse<InactiveMsg>(body);
                        _coordinator.Post(() => _coordinator.OnInactive(inactive, hello.Version));
                        break;
                    case Frames.OfferToWindows:
                        _coordinator.RegisterDrag(FrameConnection.Parse<OfferMsg>(body));
                        break;
                    default:
                        OnCopyFrame(type, body, hello);
                        break;
                }
            }
        }
        finally
        {
            // A reconnect replaced this connection: the new one is live, so
            // its status and its drags are left alone.
            bool current;
            lock (_controlLock)
            {
                current = _control == conn;
                if (current) _control = null;
            }
            if (current)
            {
                ShowBridges();
                _coordinator.Post(_coordinator.OnBridgeDisconnected);
                Log.Write($"Bridge {hello.Name} disconnected.");
            }
            else
            {
                Log.Write($"Bridge {hello.Name}'s previous connection ended (replaced by a reconnect).");
            }
        }
    }

    /// A bridge that only does file copies: any number of them, next to the
    /// one that also does drags.
    void RunCopies(FrameConnection conn, HelloMsg hello, EndPoint? peer)
    {
        lock (_controlLock)
        {
            if (_copying.TryGetValue(hello.Name, out var old)) old.Dispose(); // reconnected
            _copying[hello.Name] = conn;
        }
        Log.Write($"Bridge {hello.Name} connected from {peer}, for file copies.");
        ShowBridges();
        WarnAboutSetup(hello);
        try
        {
            while (true)
            {
                var (type, body) = conn.ReadFrame();
                OnCopyFrame(type, body, hello);
            }
        }
        finally
        {
            lock (_controlLock)
            {
                if (_copying.TryGetValue(hello.Name, out var current) && current == conn) _copying.Remove(hello.Name);
            }
            ShowBridges();
            Log.Write($"Bridge {hello.Name}'s connection for file copies ended.");
        }
    }

    /// What every bridge can send.
    void OnCopyFrame(uint type, byte[] body, HelloMsg hello)
    {
        switch (type)
        {
            case Frames.ClipboardToWindows:
                _coordinator.RegisterCopy(FrameConnection.Parse<OfferMsg>(body));
                break;
            case Frames.Cancel:
                // Its transfer is cut here, at once; its drag (if any) ends
                // on the UI thread.
                var cancel = FrameConnection.Parse<CancelMsg>(body);
                Log.Write($"Bridge {hello.Name} cancelled transfer {cancel.Id}.");
                Transfers.Cancel(cancel.Id, hello.Name);
                _coordinator.Post(() => _coordinator.OnCancel(cancel.Id));
                break;
            default:
                Log.Write($"Ignoring control frame {type}.");
                break;
        }
    }

    /// The connected bridges' names on the tray.
    void ShowBridges()
    {
        lock (_controlLock)
        {
            var names = _copying.Keys.ToList();
            if (_control != null && _controlName != null) names.Insert(0, _controlName);
            _status(names.Count == 0 ? null : string.Join(", ", names.Distinct(StringComparer.OrdinalIgnoreCase)));
        }
    }

    void WarnAboutSetup(HelloMsg hello)
    {
        if (Config.MwbSetupProblem(hello.Name) is string problem)
        {
            Log.Write(problem);
            bool first;
            lock (_warned) first = _warned.Add(hello.Name);
            if (first) _warn(problem);
        }
    }

    /// Stops every transfer going on (the tray's "Cancel transfer"): tells
    /// the bridge first, so it takes the closed connection for a cancel,
    /// then cuts it here.
    public void CancelAll()
    {
        foreach (var t in Transfers.Snapshot())
        {
            Log.Write($"Cancelling transfer {t.Id}.");
            Send(Frames.Cancel, new CancelMsg(t.Id));
            Transfers.Cancel(t.Id);
            _coordinator.Post(() => _coordinator.OnCancel(t.Id));
        }
    }

    void RunData(FrameConnection conn, HelloMsg hello, ulong id, TcpClient client)
    {
        if (hello.Op == "get")
        {
            var files = _coordinator.FilesToMac(id) ?? throw new IOException($"no drag {id} to send");
            long total = 0;
            foreach (var f in files)
            {
                try { total += new FileInfo(f.Path).Length; } catch (Exception) { }
            }
            var transfer = Transfers.Begin(id, true, total, client.Close, hello.Name) ?? throw new IOException($"transfer {id} was cancelled");
            try
            {
                conn.SendFiles(files, transfer.Add);
            }
            catch (Exception) when (transfer.Cancelled)
            {
                throw new IOException($"transfer {id} was cancelled");
            }
            finally
            {
                Transfers.End(transfer);
            }
            Log.Write($"[to-mac] Sent drag {id}'s {files.Length} file(s).");
        }
        else if (hello.Op == "put")
        {
            // The offer comes over the control connection; give it a moment.
            Task<IncomingDrop>? offer = null;
            for (var i = 0; i < 40 && (offer = _coordinator.FromMac(id)) == null; i++) Thread.Sleep(50);
            if (offer == null) throw new IOException($"no drag {id} to receive");
            // However long its folders take to lay out: the bridge's
            // sending just waits.
            var drop = offer.GetAwaiter().GetResult();
            var transfer = Transfers.Begin(id, false, drop.Total, client.Close, hello.Name);
            if (transfer == null)
            {
                drop.Fail();
                throw new IOException($"transfer {id} was cancelled");
            }
            try
            {
                conn.ReceiveFiles(h => drop.Paths[h.Index], drop.FileDone, transfer.Add);
            }
            catch (Exception) when (transfer.Cancelled)
            {
                drop.Fail();
                throw new IOException($"transfer {id} was cancelled");
            }
            catch
            {
                drop.Fail();
                throw;
            }
            finally
            {
                Transfers.End(transfer);
            }
        }
    }
}
