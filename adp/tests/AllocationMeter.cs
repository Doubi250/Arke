// Dedicated Windows benchmark. Never include the simulated provider's files
// in client allocation. Deduplicate NTFS file IDs across same-volume renames.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Threading;
using System.Threading.Tasks;
using Microsoft.Win32.SafeHandles;
public sealed class AllocationMeter : IDisposable {
    [StructLayout(LayoutKind.Sequential)]
    struct Standard { public long Allocation, Eof; public uint Links; public byte Pending, Dir; }
    [StructLayout(LayoutKind.Sequential)]
    struct FileId { public ulong Volume, Low, High; }
    [DllImport("kernel32.dll", SetLastError=true, EntryPoint="GetFileInformationByHandleEx")]
    static extern bool Query(SafeFileHandle h, int kind, out Standard info, int size);
    [DllImport("kernel32.dll", SetLastError=true, EntryPoint="GetFileInformationByHandleEx")]
    static extern bool QueryId(SafeFileHandle h, int kind, out FileId info, int size);

    [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)]
    static extern SafeFileHandle CreateFileW(string name, uint access, uint share, IntPtr sa,
        uint creation, uint flags, IntPtr template);

    readonly string cache, home;
    readonly DriveInfo clientVolume, indexVolume;
    readonly StreamWriter samples;
    readonly Stopwatch timer = Stopwatch.StartNew();
    readonly CancellationTokenSource stop = new();
    readonly Task worker;
    readonly HashSet<FileId> ids = new();
    long baseline;
    public long Peak {get; private set;}
    public int Count {get; private set;}
    public volatile string Phase = "baseline";

    public AllocationMeter(string cache, string home, string log) {
        this.cache = cache;
        this.home = home;
        clientVolume = new DriveInfo(Path.GetPathRoot(cache));
        indexVolume = new DriveInfo(Path.GetPathRoot(home));
        if (clientVolume.Name==indexVolume.Name || clientVolume.DriveFormat!="NTFS")
            throw new InvalidOperationException("Separate remote and NTFS cache volumes required");
        samples = new StreamWriter(new FileStream(log,FileMode.CreateNew,FileAccess.Write,FileShare.Read));
        samples.WriteLine("ms,phase,allocated,delta,clientFree,indexFree,files");
        Capture();
        worker = Task.Run(() => {
            while (!stop.Token.WaitHandle.WaitOne(60)) Capture();
        });
    }
    long Measure(string root, bool isHome) {
        long sum = 0;
        foreach (var p in Directory.EnumerateFileSystemEntries(root)) {
            if (isHome && Path.GetFileName(p) == "lab-drive") continue;
            try {
                var attrs = File.GetAttributes(p);
                if ((attrs & FileAttributes.ReparsePoint) != 0) throw new IOException("Unexpected reparse point");
                if ((attrs & FileAttributes.Directory) != 0) {sum += Measure(p,false);continue;}
                if ((attrs & (FileAttributes.SparseFile | FileAttributes.Compressed)) != 0)
                    throw new IOException("Unexpected sparse or compressed file");
                // Zero requested access allows metadata queries while CopyFile
                // owns the exclusive data handle in the old release.
                using var h = CreateFileW(@"\\?\" + Path.GetFullPath(p),0,7,IntPtr.Zero,3,0,IntPtr.Zero);
                if(h.IsInvalid) {
                    var code = Marshal.GetLastWin32Error();
                    if (code == 2) continue;
                    throw new Win32Exception(code, $"Metadata open failed ({code}) for {p}");
                }
                if (!QueryId(h,18,out FileId id,Marshal.SizeOf<FileId>())) throw new Win32Exception();
                if (!ids.Add(id)) continue;
                if (!Query(h,1,out Standard info,Marshal.SizeOf<Standard>())) throw new Win32Exception();
                sum += info.Allocation;
            } catch (FileNotFoundException) { /* renamed between listing and open */ }
        }
        return sum;
    }
    public void Capture() {
        lock(ids) {
            ids.Clear();
            var total = Measure(cache,false) + Measure(home,true);
            if (Count++ == 0) baseline = total;
            Peak = Math.Max(Peak,total-baseline);
            samples.WriteLine($"{timer.ElapsedMilliseconds},{Phase},{total},{total-baseline},{clientVolume.AvailableFreeSpace},{indexVolume.AvailableFreeSpace},{ids.Count}");
            samples.Flush();
        }
    }
    public void Dispose() {
        stop.Cancel();
        try {worker.GetAwaiter().GetResult();} finally {samples.Dispose();stop.Dispose();}
    }
    // Non-compressible deterministic bytes. Mix the absolute word offset
    // (SplitMix64) so every random read can be verified independently.
    static void Fill(byte[] block, long firstByte) {
        unchecked {
            for (var i=0;i<block.Length;i+=8) {
                ulong x = 0x20261214UL + ((ulong)(firstByte+i)/8+1)*0x9E3779B97F4A7C15UL;
                x = (x ^ (x >> 30)) * 0xBF58476D1CE4E5B9UL;
                x = (x ^ (x >> 27)) * 0x94D049BB133111EBUL;
                BinaryPrimitives.WriteUInt64LittleEndian(block.AsSpan(i), x ^ (x >> 31));
            }
        }
    }
    public string Write(string path,long size) {
        var buf = new byte[1024*1024];
        using var hash=IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
        Phase = "writing";
        using(var f = new FileStream(path,FileMode.CreateNew,FileAccess.Write,FileShare.Read,1)) {
            for (long i=0;i<size;i+=buf.Length) {
                Fill(buf,i);
                hash.AppendData(buf);
                f.Write(buf);
            }
            f.Flush(true);
            Capture();
        }
        Phase = "closed";
        Capture();
        return Convert.ToHexString(hash.GetHashAndReset());
    }
    public static void CheckRanges(string path, long size) {
        var expected = new byte[65536];
        var actual = new byte[expected.Length];
        var random = new Random(20261214);
        using var f = new FileStream(path,FileMode.Open,FileAccess.Read,FileShare.Read,1,FileOptions.RandomAccess);
        long part = 8*1024*1024;
        for (var i=0;i<128;i++) {
            long pos = random.Next(1,(int)(size/part))*part - random.Next(1,8192)*8;
            Fill(expected,pos);
            f.Position = pos;
            f.ReadExactly(actual);
            if (!actual.AsSpan().SequenceEqual(expected)) throw new IOException("Cross-block read mismatch");
        }
    }
}
