using System.Net;
using System.Net.Sockets;
using MwbBridgeCompanion;

var failures = 0;
void Check(bool ok, string what)
{
    Console.WriteLine($"{(ok ? "ok  " : "FAIL")} {what}");
    if (!ok) failures++;
}

const string Key = "SharedKey0123456";
var listener = new TcpListener(IPAddress.Loopback, 0);
listener.Start();
var port = ((IPEndPoint)listener.LocalEndpoint).Port;
var serverTask = Task.Run(() => FrameConnection.Open(listener.AcceptTcpClient(), Key));
using var client = FrameConnection.Open(new TcpClient("127.0.0.1", port), Key);
using var server = await serverTask;

// Empty frames (Active, FileEnd, Done) once crashed the decryptor.
client.WriteFrame(Frames.Active, ReadOnlySpan<byte>.Empty);
client.WriteJson(Frames.Inactive, new InactiveMsg(true));
client.WriteJson(Frames.Hello, new HelloMsg("control", "mac", Version: Frames.Version));
var (t1, b1) = server.ReadFrame();
Check(t1 == Frames.Active && b1.Length == 0, "an empty frame arrives empty");
Check(FrameConnection.OwnSalt(Key).Salt.SequenceEqual(FrameConnection.OwnSalt(Key).Salt) && !FrameConnection.OwnSalt(Key).Salt.SequenceEqual(FrameConnection.OwnSalt(Key + "x").Salt), "this side keeps one salt per security key");
var someSalt = new byte[16];
Check(FrameConnection.PeerKey(Key, someSalt).SequenceEqual(FrameConnection.Derive(Key, someSalt)) && FrameConnection.PeerKey(Key, someSalt).SequenceEqual(FrameConnection.Derive(Key, someSalt)), "a cached peer key matches a fresh derivation");
Check(server.ReadJson<InactiveMsg>(Frames.Inactive).DragOver, "JSON uses the bridge's snake_case names");
Check(server.ReadJson<HelloMsg>(Frames.Hello).Version == Frames.Version, "the hello carries the protocol version");
Check(FrameConnection.Parse<HelloMsg>(System.Text.Encoding.UTF8.GetBytes("{\"role\":\"control\",\"name\":\"mac\"}")).Version == 0, "a hello without a version is version 0");

// Two files with the same name in one offer mustn't overwrite each other.
Check(Names.Unique(new[] { "a.txt", "A.txt", "a.txt", "b" }).SequenceEqual(new[] { "a.txt", "A (2).txt", "a (3).txt", "b" }), "same-named files get unique names");
Check(Names.Unique(new[] { "x:y?.txt", "..", "" }).SequenceEqual(new[] { "x_y_.txt", "file", "file (2)" }), "unsafe names are cleaned up, then made unique");
Check(Names.Unique(new[] { "notes.txt", "notes.txt. " }).SequenceEqual(new[] { "notes.txt", "notes (2).txt" }), "trailing dots don't make a name different");

// An older bridge sends button_held; a newer one drag_over (and button_held
// for older companions).
InactiveMsg Inactive(string json) => FrameConnection.Parse<InactiveMsg>(System.Text.Encoding.UTF8.GetBytes(json));
var v1 = Inactive("{\"button_held\":true}");
// Let go on the Mac, then pressed again for something else: still ended.
var dropped = Inactive("{\"drag_over\":false,\"button_held\":true,\"let_go\":true}");
Check(v1.DragCameBack(0) && !dropped.DragCameBack(2), "INACTIVE is read the way the bridge's version means it");
Check(Inactive("{\"drag_over\":false,\"button_held\":false,\"let_go\":false}").DragCameBack(2), "a quick bounce that beat the offer came back");
Check(Inactive("{\"drag_over\":true,\"button_held\":true,\"let_go\":false}").DragCameBack(2), "a drag still over the Mac came back");

var dir = Path.Combine(Path.GetTempPath(), $"companion-tests-{Environment.ProcessId}");
Directory.CreateDirectory(dir);
var big = Enumerable.Range(0, Frames.ChunkSize + 1000).Select(i => (byte)(i % 251)).ToArray();
File.WriteAllBytes(Path.Combine(dir, "big.bin"), big);
File.WriteAllBytes(Path.Combine(dir, "empty.txt"), Array.Empty<byte>());
long sentBytes = 0, receivedBytes = 0;
var sent = Task.Run(() => client.SendFiles(new[] { (Path.Combine(dir, "big.bin"), "big.bin"), (Path.Combine(dir, "gone.txt"), "gone.txt"), (Path.Combine(dir, "empty.txt"), "empty.txt") }, n => sentBytes += n));
var done = new List<int>();
server.ReceiveFiles(h => Path.Combine(dir, "got-" + h.Name), done.Add, n => receivedBytes += n);
await sent;
Check(sentBytes == big.Length && receivedBytes == big.Length, "progress counts every byte, both ways");
Check(File.Exists(Path.Combine(dir, "got-gone.txt")) && new FileInfo(Path.Combine(dir, "got-gone.txt")).Length == 0, "a file gone since the offer arrives empty, keeping the others' places");
Check(File.ReadAllBytes(Path.Combine(dir, "got-big.bin")).SequenceEqual(big), "a file bigger than a chunk arrives intact");

// A transfer that breaks off leaves its file closed, so it can be deleted.
client.WriteJson(Frames.FileHeader, new FileHeaderMsg(0, "part.bin", 10));
client.WriteFrame(Frames.FileChunk, new byte[] { 1, 2, 3 });
client.WriteFrame(Frames.Active, ReadOnlySpan<byte>.Empty);
var broke = false;
try { server.ReceiveFiles(h => Path.Combine(dir, "got-" + h.Name), _ => { }); } catch (IOException) { broke = true; }
var closed = true;
try { using var again = new FileStream(Path.Combine(dir, "got-part.bin"), FileMode.Open, FileAccess.ReadWrite, FileShare.None); } catch (IOException) { closed = false; }
Check(broke && closed, "a transfer that breaks off closes its file");
var tooBig = false;
try { client.WriteFrame(Frames.OfferToMac, new byte[Frames.MaxFrameSize + 1]); } catch (ArgumentException) { tooBig = true; }
client.WriteFrame(Frames.Active, ReadOnlySpan<byte>.Empty);
Check(tooBig && server.ReadFrame().Type == Frames.Active, "a message over the limit is refused before any of it goes out");
Check(File.Exists(Path.Combine(dir, "got-empty.txt")) && new FileInfo(Path.Combine(dir, "got-empty.txt")).Length == 0, "an empty file arrives");
Check(done.SequenceEqual(new[] { 0, 1, 2 }), "each file is reported done, in order");
// Offered at 10 bytes, only 5 left by the time it's sent: kept, and the next still arrives.
var resized = Task.Run(() =>
{
    client.WriteJson(Frames.FileHeader, new FileHeaderMsg(0, "log.txt", 10));
    client.WriteFrame(Frames.FileChunk, "short"u8);
    client.WriteFrame(Frames.FileEnd, ReadOnlySpan<byte>.Empty);
    client.WriteJson(Frames.FileHeader, new FileHeaderMsg(1, "next.txt", 2));
    client.WriteFrame(Frames.FileChunk, "ok"u8);
    client.WriteFrame(Frames.FileEnd, ReadOnlySpan<byte>.Empty);
    client.WriteFrame(Frames.Done, ReadOnlySpan<byte>.Empty);
});
var resizedDone = new List<int>();
server.ReceiveFiles(h => Path.Combine(dir, "resized-" + h.Name), resizedDone.Add);
await resized;
Check(File.ReadAllText(Path.Combine(dir, "resized-log.txt")) == "short" && File.ReadAllText(Path.Combine(dir, "resized-next.txt")) == "ok" && resizedDone.Count == 2, "a file that changed size doesn't stop the rest");

// Folders: offered as their files with relative names, rebuilt on arrival.
Directory.CreateDirectory(Path.Combine(dir, "photos", "2026"));
Directory.CreateDirectory(Path.Combine(dir, "photos", "empty"));
File.WriteAllBytes(Path.Combine(dir, "photos", "b.jpg"), new byte[] { 1 });
File.WriteAllBytes(Path.Combine(dir, "photos", "2026", "a.jpg"), new byte[] { 2 });
var skippedItems = new List<string>();
var expanded = Names.Expand(new[] { Path.Combine(dir, "photos"), Path.Combine(dir, "big.bin"), Path.Combine(dir, "missing") }, skippedItems.Add);
Check(expanded.Select(e => e.Name).SequenceEqual(new[] { "photos/b.jpg", "photos/2026/a.jpg", "big.bin" }), "a folder is offered as its files, by path from the folder");
Check(expanded[0].Size == 1 && expanded[2].Size == (ulong)big.Length, "sizes come with the files");
Check(skippedItems.SequenceEqual(new[] { Path.Combine(dir, "missing") }), "what can't be read is reported, not offered");
var (laidOut, topLevel) = Names.Layout(new[] { "photos/2026/a.jpg", "photos/b.jpg", "photos", "../evil.txt", "photos/2026/a.jpg", "x/y:z.txt" });
var sep = Path.DirectorySeparatorChar;
Check(laidOut.SequenceEqual(new[] { $"photos{sep}2026{sep}a.jpg", $"photos{sep}b.jpg", "photos (2)", "evil.txt", $"photos{sep}2026{sep}a (2).jpg", $"x{sep}y_z.txt" }), "folders are rebuilt safely, without climbing out");
Check(topLevel.SequenceEqual(new[] { "photos", "photos (2)", "evil.txt", "x" }), "only top-level items are handed on");
var (collided, collidedTop) = Names.Layout(new[] { "docs/readme.", "docs/readme/notes.txt", "Photos/a.txt", "photos/a.txt", "CON/x.txt", "lpt1.log" });
Check(collided.SequenceEqual(new[] { $"docs{sep}readme", $"docs{sep}readme (2){sep}notes.txt", $"Photos{sep}a.txt", $"photos (2){sep}a.txt", $"_CON{sep}x.txt", "_lpt1.log" }), "names Windows can't tell apart, or would read as devices, get their own");
Check(collidedTop.SequenceEqual(new[] { "docs", "Photos", "photos (2)", "_CON", "_lpt1.log" }), "each offered folder is one top-level item");
Check(Names.Safe("COM10") == "COM10" && Names.Safe("aux.txt") == "_aux.txt" && Names.Safe("console") == "console", "only real device names are changed");
Directory.Delete(dir, recursive: true);

// Transfers: progress as the bridge words it, and cancels.
var secs = (int s) => TimeSpan.FromSeconds(s);
Check(Transfers.ProgressLine(new[] { (true, 5L, 10L, secs(0)) }, "Windows") == null, "a transfer under a second isn't shown");
Check(Transfers.ProgressLine(new[] { (true, 120L << 20, 260L << 20, secs(2)) }, "Windows") == ("Sending to Windows: 120 MB of 260 MB (46%)", 46), "one transfer's progress reads as on the bridge");
Check(Transfers.ProgressLine(new[] { (false, 512L, 3L << 20, secs(2)) }, "alan-mac")?.Line == "Receiving from alan-mac: 1 KB of 3.0 MB (0%)", "sizes read as on the bridge");
Check(Transfers.ProgressLine(new[] { (false, 1L, 2L, secs(2)), (true, 1L, 2L, secs(5)) }, "W")?.Line == "2 transfers with W: 1 KB of 1 KB (50%)", "several transfers are summed");
Check(Transfers.FormatSize(3L << 30) == "3.0 GB" && Transfers.Percent(0, 0) == 0 && Transfers.Percent(200, 100) == 100, "sizes and percentages at the edges");
var aborted = false;
var running = Transfers.Begin(1, false, 100, () => aborted = true, "mac")!;
running.Add(40);
Check(Transfers.Snapshot().Single().Done == 40, "a running transfer reports its bytes");
Check(Transfers.Cancel(1) && aborted && running.Cancelled, "a cancel cuts a running transfer");
Transfers.End(running);
Check(Transfers.Snapshot().Length == 0, "an ended transfer is gone");
Check(!Transfers.Cancel(2) && Transfers.Begin(2, true, 1, () => { }, "mac") == null && Transfers.Begin(3, true, 1, () => { }, "mac") != null, "a transfer cancelled before it starts is refused");
// Files copied on Windows go to every bridge under one id.
var cutMac = false;
var cutLinux = false;
var toMac = Transfers.Begin(4, true, 1, () => cutMac = true, "mac")!;
var toLinux = Transfers.Begin(4, true, 1, () => cutLinux = true, "omarchy")!;
Check(Transfers.Cancel(4, "Mac") && cutMac && !cutLinux && !toLinux.Cancelled, "a bridge's cancel only stops its own transfer");
Check(Transfers.Begin(4, true, 1, () => { }, "mac") == null, "and refuses another try by it");
Transfers.End(toMac);
Check(Transfers.Snapshot().Contains(toLinux), "one ending leaves the other's alone");
Check(Transfers.Cancel(4) && cutLinux, "a cancel here stops all of them");
Transfers.End(toLinux);

// Setup check: the bridge has to be in both of PowerToys' lists.
System.Text.Json.JsonElement Props(string json) => System.Text.Json.JsonDocument.Parse(json).RootElement;
Check(SetupCheck.Problem(Props("{\"MachineMatrixString\":[\"alan-mac\",\"WINPC\",\"\",\"\"],\"MachinePool\":{\"value\":\"WINPC:1,alan-mac:2,:,:\"}}"), "Alan-Mac") == null, "a bridge in both lists is set up (names ignore case)");
Check(SetupCheck.Problem(Props("{\"MachineMatrixString\":{\"value\":[\"WINPC\",\"\",\"\",\"\"]},\"MachinePool\":{\"value\":\"WINPC:1,alan-mac:2,:,:\"}}"), "alan-mac")!.Contains("MachineMatrixString"), "missing from the layout is reported");
Check(SetupCheck.Problem(Props("{\"MachineMatrixString\":[\"alan-mac\",\"WINPC\",\"\",\"\"],\"MachinePool\":{\"value\":\"WINPC:1,:,:,:\"}}"), "alan-mac")!.Contains("MachinePool"), "missing from the pool is reported");
Check(SetupCheck.Problem(Props("{}"), "alan-mac") == null, "settings it can't read don't produce a false alarm");
Check(SetupCheck.Problem(Props("{\"MachineMatrixString\":[\"alan-mac\",\"WINPC\",\"\",\"\"],\"MachinePool\":{\"value\":\"WINPC:1, alan-mac :2,:,:\"}}"), "alan-mac") == null, "spaces PowerToys trims in the pool don't cause a false alarm");
Check(SetupCheck.Problem(Props("{\"MachineMatrixString\":[\"alan-mac \",\"WINPC\",\"\",\"\"],\"MachinePool\":{\"value\":\"WINPC:1,alan-mac:2,:,:\"}}"), "alan-mac")!.Contains("MachineMatrixString"), "a layout slot with spaces isn't found by edge crossing");
string? Pool(string pool) => SetupCheck.Problem(Props("{\"MachineMatrixString\":[\"alan-mac\",\"WINPC\",\"\",\"\"],\"MachinePool\":{\"value\":\"" + pool + "\"}}"), "alan-mac");
Check(Pool("WINPC:1,alan-mac:2,,:")!.Contains("four") && Pool("WINPC:1,alan-mac:2,oops,:")!.Contains("four"), "one slot that isn't name:id throws the whole pool away");
Check(Pool("alan-mac:2,WINPC:1,alan-mac:0,:")!.Contains("valid ID") && Pool("alan-mac:2,WINPC:2,:,:")!.Contains("valid ID"), "a later slot can take the bridge's ID away");
Check(Pool("alan-mac:0,WINPC:1,alan-mac:2,:") == null, "a later slot can give the bridge its ID");
Check(Pool("WINPC:1,alan-mac:255,:,:")!.Contains("valid ID"), "255 is all machines, not an ID");
Check(SetupCheck.Problem(Props("{\"MachineMatrixString\":[\"alan-mac\",\"WINPC\"],\"MachinePool\":{\"value\":\"WINPC:1,alan-mac:2,:,:\"}}"), "alan-mac")!.Contains("MachineMatrixString"), "a layout without four slots is one PowerToys ignores");
Check(SetupCheck.Problem(Props("{\"MachineMatrixString\":[\"alan-mac\",\"WINPC\",\"\",\"\"],\"MachinePool\":{\"value\":\"WINPC:1,alan-mac:2\"}}"), "alan-mac")!.Contains("four"), "a pool without four slots is one PowerToys ignores");
Check(SetupCheck.Problem(Props("{\"MachineMatrixString\":[\"alan-mac\",\"WINPC\",\"\",\"\"],\"MachinePool\":{\"value\":\"WINPC:1,alan-mac:NONE,:,:\"}}"), "alan-mac")!.Contains("valid ID"), "a pool entry without a usable ID is reported");
Check(SetupCheck.Problem(Props("{\"MachineMatrixString\":[\"alan-mac\",\"WINPC\",\"\",\"\"],\"MachinePool\":{\"value\":\"WINPC:1,:,:,:,alan-mac:2\"}}"), "alan-mac") != null, "only the first four pool slots count");

// Where PowerToys parks the cursor, and where it was before (see ParkedCursor.cs).
var primary = new System.Drawing.Rectangle(0, 0, 2560, 1440);
var desktop = new System.Drawing.Rectangle(-1920, 0, 4480, 1440);
System.Drawing.Point At(int x, int y) => new(x, y);
Check(CursorHistory.IsParked(At(1280, 4), primary) && CursorHistory.IsParked(At(1279, 4), primary) && CursorHistory.IsParked(At(1280, 720), primary), "the top middle and the center of the primary screen are where PowerToys parks the cursor");
Check(!CursorHistory.IsParked(At(0, 4), primary) && !CursorHistory.IsParked(At(1280, 40), primary), "anywhere else isn't");
Check(CursorHistory.BeforeParking(new[] { At(1280, 4), At(0, 500), At(6, 500) }, primary, desktop) == At(0, 500), "the cursor was at the last point before it was parked");
Check(CursorHistory.BeforeParking(new[] { At(1280, 4), At(-5, 500), At(1280, 4), At(1279, 4), At(9, 9) }, primary, primary) == At(0, 500), "a point past the edge counts as on it, and parking twice is skipped");
Check(CursorHistory.BeforeParking(new[] { At(1280, 4), At(2600, 1500) }, primary, desktop) == At(2559, 1439), "the right and bottom edges are the last pixel");
Check(CursorHistory.BeforeParking(new[] { At(1280, 4), At(-1920, 700) }, primary, desktop) == At(-1920, 700), "a screen left of the primary one has negative positions");
Check(CursorHistory.BeforeParking(new[] { At(1285, 3), At(1240, -30), At(1280, 4), At(1310, 9), At(1280, 4), At(0, 500), At(6, 500) }, primary, desktop) == At(0, 500), "moves PowerToys took for the other machine, recorded around the parked position, are skipped");
Check(CursorHistory.BeforeParking(new[] { At(1285, 3), At(1279, 5) }, primary, desktop) == null, "nothing but those leaves the cursor parked");
Check(CursorHistory.BeforeParking(new[] { At(1290, 730), At(1280, 720), At(2559, 90) }, primary, primary) == At(2559, 90), "the same goes for the center of the screen");
Check(CursorHistory.BeforeParking(new[] { At(1280, 4) }, primary, desktop) == null && CursorHistory.BeforeParking(Array.Empty<System.Drawing.Point>(), primary, desktop) == null, "no known position leaves the cursor parked");
Check(CursorHistory.Unpack(0xFFFF, 0x01F4) == At(-1, 500), "the history's 16-bit positions can be negative");

return failures == 0 ? 0 : 1;
