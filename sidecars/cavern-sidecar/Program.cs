using System.Buffers.Binary;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
using Cavern;
using Cavern.Format;
using Cavern.Format.Renderers;

namespace CavernSidecar;

internal enum RenderMode : byte
{
    Binaural = 0,
    Speaker = 1,
    Stereo = 2,
    Layout714 = 3,
}

internal enum CommandType : byte
{
    OpenPath = 0x01,
    OpenChunkStart = 0x02,
    OpenChunkData = 0x03,
    OpenChunkEnd = 0x04,
    Seek = 0x05,
    SetMode = 0x06,
    ReadFrames = 0x07,
    Stop = 0x08,
    Ping = 0x09,
    Shutdown = 0x0A,
}

internal enum ResponseType : byte
{
    Metadata = 0x81,
    Pcm = 0x82,
    Eof = 0x83,
    Error = 0x84,
    Pong = 0x85,
    Ok = 0x86,
}

/// <summary>
/// Pure-C#, zero-dependency streaming Matroska (EBML) TrueHD elementary stream demuxer.
/// Parses EBML -> Segment -> Tracks -> TrackEntry (CodecID == A_TRUEHD / A_MLP, including
/// optional header-stripping ContentCompression) and streams Cluster -> SimpleBlock /
/// BlockGroup -> Block payloads with full support for No-lacing, Xiph lacing, Fixed-size
/// lacing, and EBML lacing. Eliminates any runtime dependency on ffmpeg.
/// </summary>
internal static class MatroskaTrueHdDemuxer
{
    private const uint IdEbml = 0x1A45DFA3;
    private const uint IdSegment = 0x18538067;
    private const uint IdTracks = 0x1654AE6B;
    private const uint IdTrackEntry = 0xAE;
    private const uint IdTrackNumber = 0xD7;
    private const uint IdCodecId = 0x86;
    private const uint IdContentEncodings = 0x6D80;
    private const uint IdContentEncoding = 0x6240;
    private const uint IdContentCompression = 0x5034;
    private const uint IdContentCompAlgo = 0x4254;
    private const uint IdContentCompSettings = 0x4255;
    private const uint IdCluster = 0x1F43B675;
    private const uint IdSimpleBlock = 0xA3;
    private const uint IdBlockGroup = 0xA0;
    private const uint IdBlock = 0xA1;

    private readonly struct TrueHdTrackInfo
    {
        public readonly ulong TrackNumber;
        public readonly byte[]? HeaderStripPrefix;

        public TrueHdTrackInfo(ulong trackNumber, byte[]? headerStripPrefix)
        {
            TrackNumber = trackNumber;
            HeaderStripPrefix = headerStripPrefix;
        }
    }

    public static bool TryExtract(string containerPath, string outputThdPath)
    {
        using var inFs = new FileStream(
            containerPath,
            FileMode.Open,
            FileAccess.Read,
            FileShare.Read,
            bufferSize: 256 * 1024,
            FileOptions.SequentialScan);
        using var outFs = new FileStream(
            outputThdPath,
            FileMode.Create,
            FileAccess.Write,
            FileShare.None,
            bufferSize: 256 * 1024,
            FileOptions.SequentialScan);
        return TryExtract(inFs, outFs);
    }

    public static bool TryExtract(Stream src, Stream dst)
    {
        if (!src.CanSeek || src.Length < 16) return false;
        src.Position = 0;

        // Verify EBML header magic (0x1A 0x45 0xDF 0xA3)
        if (!TryReadElementHeader(src, out uint firstId, out long firstSize, out bool firstUnknown)
            || firstId != IdEbml
            || firstUnknown
            || firstSize < 0)
        {
            return false;
        }
        src.Position += firstSize;

        // Locate Segment (0x18538067)
        long segEnd = src.Length;
        bool foundSegment = false;
        while (src.Position < src.Length)
        {
            if (!TryReadElementHeader(src, out uint id, out long size, out bool isUnknown))
            {
                break;
            }
            if (id == IdSegment)
            {
                segEnd = isUnknown ? src.Length : Math.Min(src.Length, src.Position + size);
                foundSegment = true;
                break;
            }
            if (isUnknown || size < 0) break;
            src.Position = Math.Min(src.Length, src.Position + size);
        }
        if (!foundSegment) return false;

        long segContentStart = src.Position;

        // Pass 1: find Tracks (0x1654AE6B) to identify the A_TRUEHD / A_MLP TrackNumber
        TrueHdTrackInfo? targetTrack = null;
        while (src.Position < segEnd)
        {
            long elemStart = src.Position;
            if (!TryReadElementHeader(src, out uint id, out long size, out bool isUnknown))
            {
                break;
            }
            if (id == IdTracks)
            {
                long tracksEnd = isUnknown ? segEnd : Math.Min(segEnd, src.Position + size);
                targetTrack = ParseTracksForTrueHd(src, tracksEnd);
                if (targetTrack.HasValue) break;
                src.Position = tracksEnd;
                continue;
            }
            if (id == IdCluster)
            {
                // Clusters come after Tracks in standard Matroska; stop Pass 1 only if Tracks wasn't found yet
                // by skipping past this Cluster if size is known, otherwise break.
                if (isUnknown || size < 0) break;
                src.Position = Math.Min(segEnd, src.Position + size);
                continue;
            }
            if (isUnknown || size < 0) break;
            long nextPos = src.Position + size;
            if (nextPos <= elemStart) break;
            src.Position = Math.Min(segEnd, nextPos);
        }

        if (!targetTrack.HasValue) return false;

        // Pass 2: stream every Cluster -> SimpleBlock / BlockGroup -> Block for targetTrack
        src.Position = segContentStart;
        byte[] blockBuf = new byte[64 * 1024];
        long totalBytesWritten = 0;

        while (src.Position < segEnd)
        {
            long elemStart = src.Position;
            if (!TryReadElementHeader(src, out uint id, out long size, out bool isUnknown))
            {
                break;
            }
            if (id == IdCluster)
            {
                long clusterEnd = isUnknown ? segEnd : Math.Min(segEnd, src.Position + size);
                totalBytesWritten += ExtractClusterBlocks(
                    src,
                    clusterEnd,
                    isUnknown,
                    targetTrack.Value,
                    dst,
                    ref blockBuf);
                if (!isUnknown)
                {
                    src.Position = clusterEnd;
                }
                continue;
            }
            if (isUnknown || size < 0) break;
            long nextPos = src.Position + size;
            if (nextPos <= elemStart) break;
            src.Position = Math.Min(segEnd, nextPos);
        }

        dst.Flush();
        return totalBytesWritten > 0;
    }

    private static TrueHdTrackInfo? ParseTracksForTrueHd(Stream src, long tracksEnd)
    {
        while (src.Position < tracksEnd)
        {
            long elemStart = src.Position;
            if (!TryReadElementHeader(src, out uint id, out long size, out bool isUnknown))
            {
                break;
            }
            long elemEnd = isUnknown ? tracksEnd : Math.Min(tracksEnd, src.Position + size);
            if (id == IdTrackEntry)
            {
                var info = ParseTrackEntry(src, elemEnd);
                if (info.HasValue) return info;
            }
            if (elemEnd <= elemStart) break;
            src.Position = elemEnd;
        }
        return null;
    }

    private static TrueHdTrackInfo? ParseTrackEntry(Stream src, long entryEnd)
    {
        ulong? trackNum = null;
        string? codecId = null;
        byte[]? headerStripPrefix = null;

        while (src.Position < entryEnd)
        {
            long elemStart = src.Position;
            if (!TryReadElementHeader(src, out uint id, out long size, out bool isUnknown))
            {
                break;
            }
            long elemEnd = isUnknown ? entryEnd : Math.Min(entryEnd, src.Position + size);
            if (!isUnknown && size >= 0 && elemEnd <= entryEnd)
            {
                if (id == IdTrackNumber && size >= 1 && size <= 8)
                {
                    trackNum = ReadBigEndianUint(src, (int)size);
                }
                else if (id == IdCodecId && size >= 1 && size <= 64)
                {
                    byte[] codecBytes = new byte[(int)size];
                    if (ReadExact(src, codecBytes, (int)size))
                    {
                        codecId = Encoding.ASCII.GetString(codecBytes).TrimEnd('\0');
                    }
                }
                else if (id == IdContentEncodings)
                {
                    headerStripPrefix = ParseContentEncodings(src, elemEnd);
                }
            }
            if (elemEnd <= elemStart) break;
            src.Position = elemEnd;
        }

        if (trackNum.HasValue
            && !string.IsNullOrEmpty(codecId)
            && (codecId.Equals("A_TRUEHD", StringComparison.OrdinalIgnoreCase)
                || codecId.Equals("A_MLP", StringComparison.OrdinalIgnoreCase)))
        {
            return new TrueHdTrackInfo(trackNum.Value, headerStripPrefix);
        }
        return null;
    }

    private static byte[]? ParseContentEncodings(Stream src, long end)
    {
        while (src.Position < end)
        {
            long elemStart = src.Position;
            if (!TryReadElementHeader(src, out uint id, out long size, out bool isUnknown)) break;
            long elemEnd = isUnknown ? end : Math.Min(end, src.Position + size);
            if (id == IdContentEncoding)
            {
                while (src.Position < elemEnd)
                {
                    long subStart = src.Position;
                    if (!TryReadElementHeader(src, out uint subId, out long subSize, out bool subUnknown)) break;
                    long subEnd = subUnknown ? elemEnd : Math.Min(elemEnd, src.Position + subSize);
                    if (subId == IdContentCompression)
                    {
                        ulong algo = 0;
                        byte[]? settings = null;
                        while (src.Position < subEnd)
                        {
                            long cStart = src.Position;
                            if (!TryReadElementHeader(src, out uint cId, out long cSize, out bool cUnknown)) break;
                            long cEnd = cUnknown ? subEnd : Math.Min(subEnd, src.Position + cSize);
                            if (!cUnknown && cSize >= 0 && cEnd <= subEnd)
                            {
                                if (cId == IdContentCompAlgo && cSize >= 1 && cSize <= 8)
                                {
                                    algo = ReadBigEndianUint(src, (int)cSize);
                                }
                                else if (cId == IdContentCompSettings && cSize >= 1 && cSize <= 256)
                                {
                                    settings = new byte[(int)cSize];
                                    if (!ReadExact(src, settings, (int)cSize)) settings = null;
                                }
                            }
                            if (cEnd <= cStart) break;
                            src.Position = cEnd;
                        }
                        if (algo == 3 && settings is { Length: > 0 })
                        {
                            return settings;
                        }
                    }
                    if (subEnd <= subStart) break;
                    src.Position = subEnd;
                }
            }
            if (elemEnd <= elemStart) break;
            src.Position = elemEnd;
        }
        return null;
    }

    private static long ExtractClusterBlocks(
        Stream src,
        long clusterEnd,
        bool unknownClusterSize,
        TrueHdTrackInfo track,
        Stream dst,
        ref byte[] blockBuf)
    {
        long written = 0;
        while (src.Position < clusterEnd)
        {
            long elemStart = src.Position;
            if (!TryReadElementHeader(src, out uint id, out long size, out bool isUnknown))
            {
                break;
            }
            // If this cluster had unknown size, a new top-level Segment child (e.g. another Cluster)
            // terminates the current cluster — rewind so the outer loop handles it.
            if (unknownClusterSize && (id == IdCluster || id == IdTracks || id == IdSegment))
            {
                src.Position = elemStart;
                break;
            }
            long elemEnd = isUnknown ? clusterEnd : Math.Min(clusterEnd, src.Position + size);

            if (id == IdSimpleBlock && !isUnknown && size > 4 && size <= 16 * 1024 * 1024)
            {
                written += ProcessBlock(src, (int)size, track, dst, ref blockBuf);
            }
            else if (id == IdBlockGroup)
            {
                while (src.Position < elemEnd)
                {
                    long bgStart = src.Position;
                    if (!TryReadElementHeader(src, out uint bgId, out long bgSize, out bool bgUnknown)) break;
                    long bgEnd = bgUnknown ? elemEnd : Math.Min(elemEnd, src.Position + bgSize);
                    if (bgId == IdBlock && !bgUnknown && bgSize > 4 && bgSize <= 16 * 1024 * 1024)
                    {
                        written += ProcessBlock(src, (int)bgSize, track, dst, ref blockBuf);
                    }
                    if (bgEnd <= bgStart) break;
                    src.Position = bgEnd;
                }
            }

            if (elemEnd <= elemStart) break;
            src.Position = elemEnd;
        }
        return written;
    }

    private static long ProcessBlock(
        Stream src,
        int blockSize,
        TrueHdTrackInfo track,
        Stream dst,
        ref byte[] blockBuf)
    {
        if (blockBuf.Length < blockSize)
        {
            blockBuf = new byte[Math.Max(blockSize, blockBuf.Length * 2)];
        }
        if (!ReadExact(src, blockBuf, blockSize)) return 0;

        int pos = 0;
        if (!TryReadVintFromSpan(blockBuf.AsSpan(0, blockSize), ref pos, out ulong trackNum, out _))
        {
            return 0;
        }
        if (trackNum != track.TrackNumber) return 0;

        // Skip 2-byte relative timecode + read 1-byte flags
        if (pos + 3 > blockSize) return 0;
        byte flags = blockBuf[pos + 2];
        pos += 3;

        int lacing = (flags >> 1) & 0x03;
        byte[]? prefix = track.HeaderStripPrefix;
        long bytesWritten = 0;

        if (lacing == 0)
        {
            // No lacing: single frame
            int frameLen = blockSize - pos;
            if (frameLen > 0)
            {
                bytesWritten += WriteFrame(dst, prefix, blockBuf, pos, frameLen);
            }
            return bytesWritten;
        }

        if (pos >= blockSize) return 0;
        int frameCount = blockBuf[pos++] + 1;

        if (lacing == 1)
        {
            // Xiph lacing
            int[] sizes = new int[frameCount];
            int totalSpecified = 0;
            for (int i = 0; i < frameCount - 1; i++)
            {
                int fSize = 0;
                while (pos < blockSize)
                {
                    byte b = blockBuf[pos++];
                    fSize += b;
                    if (b < 255) break;
                }
                sizes[i] = fSize;
                totalSpecified += fSize;
            }
            int remaining = blockSize - pos;
            if (totalSpecified > remaining) return 0;
            sizes[frameCount - 1] = remaining - totalSpecified;

            for (int i = 0; i < frameCount; i++)
            {
                if (sizes[i] > 0 && pos + sizes[i] <= blockSize)
                {
                    bytesWritten += WriteFrame(dst, prefix, blockBuf, pos, sizes[i]);
                    pos += sizes[i];
                }
            }
            return bytesWritten;
        }

        if (lacing == 2)
        {
            // Fixed-size lacing
            int remaining = blockSize - pos;
            if (frameCount <= 0 || remaining % frameCount != 0) return 0;
            int eachSize = remaining / frameCount;
            for (int i = 0; i < frameCount; i++)
            {
                if (eachSize > 0)
                {
                    bytesWritten += WriteFrame(dst, prefix, blockBuf, pos, eachSize);
                    pos += eachSize;
                }
            }
            return bytesWritten;
        }

        // Lacing == 3: EBML lacing
        {
            int[] sizes = new int[frameCount];
            var span = blockBuf.AsSpan(0, blockSize);
            if (!TryReadVintFromSpan(span, ref pos, out ulong firstSize, out _)) return 0;
            sizes[0] = (int)firstSize;
            long prevSize = (long)firstSize;
            long totalSpecified = prevSize;

            for (int i = 1; i < frameCount - 1; i++)
            {
                if (!TryReadVintFromSpan(span, ref pos, out ulong rawDelta, out int vintLen)) return 0;
                long bias = (1L << (7 * vintLen - 1)) - 1;
                long curSize = prevSize + ((long)rawDelta - bias);
                if (curSize < 0) return 0;
                sizes[i] = (int)curSize;
                prevSize = curSize;
                totalSpecified += curSize;
            }

            int remaining = blockSize - pos;
            if (totalSpecified > remaining) return 0;
            sizes[frameCount - 1] = remaining - (int)totalSpecified;

            for (int i = 0; i < frameCount; i++)
            {
                if (sizes[i] > 0 && pos + sizes[i] <= blockSize)
                {
                    bytesWritten += WriteFrame(dst, prefix, blockBuf, pos, sizes[i]);
                    pos += sizes[i];
                }
            }
            return bytesWritten;
        }
    }

    private static long WriteFrame(Stream dst, byte[]? prefix, byte[] buf, int offset, int count)
    {
        long n = 0;
        if (prefix is { Length: > 0 })
        {
            dst.Write(prefix, 0, prefix.Length);
            n += prefix.Length;
        }
        dst.Write(buf, offset, count);
        return n + count;
    }

    private static bool TryReadElementHeader(Stream src, out uint id, out long size, out bool isUnknownSize)
    {
        id = 0;
        size = 0;
        isUnknownSize = false;

        int first = src.ReadByte();
        if (first < 0) return false;
        int idLen = CountVintLength((byte)first);
        if (idLen < 1 || idLen > 4) return false;

        uint rawId = (uint)first;
        for (int i = 1; i < idLen; i++)
        {
            int b = src.ReadByte();
            if (b < 0) return false;
            rawId = (rawId << 8) | (uint)b;
        }
        id = rawId;

        int sizeFirst = src.ReadByte();
        if (sizeFirst < 0) return false;
        int sizeLen = CountVintLength((byte)sizeFirst);
        if (sizeLen < 1 || sizeLen > 8) return false;

        byte mask = (byte)(0xFF >> sizeLen);
        ulong val = (ulong)(sizeFirst & mask);
        ulong allOnes = mask;
        for (int i = 1; i < sizeLen; i++)
        {
            int b = src.ReadByte();
            if (b < 0) return false;
            val = (val << 8) | (uint)b;
            allOnes = (allOnes << 8) | 0xFF;
        }

        if (val == allOnes)
        {
            isUnknownSize = true;
            size = -1;
        }
        else
        {
            size = (long)val;
        }
        return true;
    }

    private static bool TryReadVintFromSpan(ReadOnlySpan<byte> data, ref int pos, out ulong value, out int length)
    {
        value = 0;
        length = 0;
        if (pos >= data.Length) return false;
        byte first = data[pos];
        length = CountVintLength(first);
        if (length < 1 || length > 8 || pos + length > data.Length) return false;

        byte mask = (byte)(0xFF >> length);
        ulong val = (ulong)(first & mask);
        for (int i = 1; i < length; i++)
        {
            val = (val << 8) | data[pos + i];
        }
        pos += length;
        value = val;
        return true;
    }

    private static int CountVintLength(byte first)
    {
        if (first == 0) return 0;
        int len = 1;
        byte mask = 0x80;
        while ((first & mask) == 0 && len <= 8)
        {
            mask >>= 1;
            len++;
        }
        return len;
    }

    private static ulong ReadBigEndianUint(Stream src, int count)
    {
        ulong val = 0;
        for (int i = 0; i < count; i++)
        {
            int b = src.ReadByte();
            if (b < 0) break;
            val = (val << 8) | (uint)b;
        }
        return val;
    }

    private static bool ReadExact(Stream stream, byte[] buffer, int count)
    {
        int total = 0;
        while (total < count)
        {
            int n = stream.Read(buffer, total, count - total);
            if (n <= 0) return false;
            total += n;
        }
        return true;
    }
}

internal sealed class DecoderSession : IDisposable
{
    private const int DefaultSampleRate = 48000;
    private const int UpdateRate = 1024;
    // Light -1.4 dB mix headroom for 2ch fallback modes (7.1.4 runs at unity 1.0)
    // so VANTA Atmos loudness matches Native Atmos without double attenuation.
    private const float ObjectMixHeadroom = 0.85f;

    private static readonly object TempDirsLock = new();
    private static readonly HashSet<string> ActiveTempDirs = new(StringComparer.Ordinal);

    static DecoderSession()
    {
        AppDomain.CurrentDomain.ProcessExit += (_, _) => CleanupAllTempDirs();
    }

    private AudioReader? _reader;
    private Renderer? _renderer;
    private Listener? _listener;
    private Stream? _ownedStream;
    private string? _tempChunkPath;
    private string? _tempWorkDir;
    private bool _tempWorkDirIsCached;

    private RenderMode _mode = RenderMode.Binaural;
    private float _lfeGain = 1.0f;
    private float _dialnormGain = 1.0f;

    private long _samplesRendered;
    private long _totalSamples;
    private int _sampleRate = DefaultSampleRate;

    // Pre-allocated reusable output buffers to keep GC pressure near zero.
    private float[] _stereoScratch = new float[UpdateRate * 2];
    private byte[] _pcmWireScratch = new byte[UpdateRate * 2 * sizeof(float)];

    public void SetMode(RenderMode mode, float lfeGain, float dialnormGain)
    {
        _mode = mode;
        _lfeGain = Math.Clamp(lfeGain, 0.0f, 4.0f);
        _dialnormGain = Math.Clamp(dialnormGain, 0.05f, 4.0f);
        if (_listener is not null && _renderer is not null)
        {
            ConfigureListener(_listener, _renderer);
        }
    }

    public (int SampleRate, ushort Channels, bool HasObjects, ushort ObjectCount, long TotalSamples) OpenPath(string path)
    {
        Close();
        if (!File.Exists(path))
        {
            throw new FileNotFoundException($"Audio file not found: {path}", path);
        }

        if (IsTrueHdSourcePath(path))
        {
            return OpenTrueHdViaTruehdd(path, extraTempFile: null);
        }

        AudioReader reader = AudioReader.Open(path);
        if (reader is MeridianLosslessPackingReader)
        {
            reader.Dispose();
            return OpenTrueHdViaTruehdd(path, extraTempFile: null);
        }

        try
        {
            return InitializeReader(reader, ownedStream: null, tempPath: null, tempWorkDir: null);
        }
        catch (NotImplementedException)
        {
            return OpenTrueHdViaTruehdd(path, extraTempFile: null);
        }
    }

    private static bool IsTrueHdSourcePath(string path)
    {
        string ext = Path.GetExtension(path);
        if (ext.Equals(".thd", StringComparison.OrdinalIgnoreCase)
            || ext.Equals(".mlp", StringComparison.OrdinalIgnoreCase))
        {
            return true;
        }
        if (FileStartsWithTrueHdSync(path))
        {
            return true;
        }
        return MatroskaContainsTrueHd(path);
    }

    private static bool MatroskaContainsTrueHd(string path)
    {
        try
        {
            using var fs = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.Read);
            int cap = (int)Math.Min(fs.Length, 256 * 1024);
            if (cap < 16) return false;
            byte[] buf = new byte[cap];
            int n = fs.Read(buf, 0, cap);
            if (n < 16) return false;
            bool isEbml = buf[0] == 0x1A && buf[1] == 0x45 && buf[2] == 0xDF && buf[3] == 0xA3;
            if (!isEbml) return false;
            var span = buf.AsSpan(0, n);
            return span.IndexOf("A_TRUEHD"u8) >= 0 || span.IndexOf("A_MLP"u8) >= 0;
        }
        catch
        {
            return false;
        }
    }

    public static bool PreloadTrueHd(string sourcePath)
    {
        if (string.IsNullOrWhiteSpace(sourcePath) || !File.Exists(sourcePath))
        {
            return false;
        }
        if (!IsTrueHdSourcePath(sourcePath))
        {
            return false;
        }
        string? truehddPath = ResolveTruehddPath();
        if (string.IsNullOrEmpty(truehddPath))
        {
            return false;
        }
        _ = EnsureTrueHdDecodedCached(sourcePath, truehddPath, out _);
        return true;
    }

    private (int SampleRate, ushort Channels, bool HasObjects, ushort ObjectCount, long TotalSamples) OpenTrueHdViaTruehdd(
        string sourcePath,
        string? extraTempFile)
    {
        string truehddPath = ResolveTruehddPath()
            ?? throw new InvalidOperationException(
                "Dolby TrueHD Atmos decoder ('truehdd') was not found alongside the application binaries.");

        // Use persistent atomic DAMF disk cache for real local files so repeat plays
        // and prefetched next tracks start instantaneously (0 ms demux/decode).
        if (string.IsNullOrEmpty(extraTempFile))
        {
            try
            {
                (string decodedPath, string cacheDir) = EnsureTrueHdDecodedCached(sourcePath, truehddPath, out _);
                AudioReader cachedReader = AudioReader.Open(decodedPath);
                return InitializeReader(
                    cachedReader,
                    ownedStream: null,
                    tempPath: null,
                    tempWorkDir: cacheDir,
                    workDirIsCached: true);
            }
            catch (Exception ex)
            {
                Console.Error.WriteLine($"[cavern-sidecar] TrueHD cache note (falling back to temp): {ex.Message}");
            }
        }

        string workDir = CreateTempWorkDir();
        try
        {
            string decodedPath = DecodeTrueHdIntoDir(sourcePath, truehddPath, workDir);
            AudioReader reader = AudioReader.Open(decodedPath);
            return InitializeReader(
                reader,
                ownedStream: null,
                tempPath: extraTempFile,
                tempWorkDir: workDir,
                workDirIsCached: false);
        }
        catch
        {
            TryDeleteDirectory(workDir);
            TryDeleteFile(extraTempFile);
            throw;
        }
    }

    private static string DecodeTrueHdIntoDir(string sourcePath, string truehddPath, string workDir)
    {
        string ext = Path.GetExtension(sourcePath);
        bool isRawTrueHd = ext.Equals(".thd", StringComparison.OrdinalIgnoreCase)
            || ext.Equals(".mlp", StringComparison.OrdinalIgnoreCase)
            || FileStartsWithTrueHdSync(sourcePath);

        string rawThdPath;
        bool createdRawThd = false;
        if (isRawTrueHd)
        {
            rawThdPath = sourcePath;
        }
        else
        {
            rawThdPath = Path.Combine(workDir, "input.thd");
            ExtractTrueHdElementaryStream(sourcePath, rawThdPath);
            createdRawThd = true;
        }

        string masterPrefix = Path.Combine(workDir, "master");
        RunTruehddDecode(truehddPath, rawThdPath, masterPrefix);
        if (createdRawThd)
        {
            // Intermediate raw .thd is no longer needed once DAMF master is decoded.
            TryDeleteFile(rawThdPath);
        }
        return FindDecodedTrueHdOutput(workDir);
    }

    internal static string ResolveTrueHdCacheRoot()
    {
        string? explicitDir = Environment.GetEnvironmentVariable("VOID_TRUEHD_CACHE_DIR");
        if (!string.IsNullOrWhiteSpace(explicitDir))
        {
            return explicitDir;
        }
        if (OperatingSystem.IsMacOS())
        {
            string home = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
            return Path.Combine(home, "Library", "Caches", "void-engine", "truehd-cache");
        }
        if (OperatingSystem.IsWindows())
        {
            string local = Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData);
            return Path.Combine(local, "void-engine", "truehd-cache");
        }
        string? xdg = Environment.GetEnvironmentVariable("XDG_CACHE_HOME");
        string cacheBase = !string.IsNullOrWhiteSpace(xdg)
            ? xdg
            : Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), ".cache");
        return Path.Combine(cacheBase, "void-engine", "truehd-cache");
    }

    internal static long ResolveTrueHdCacheMaxBytes()
    {
        const long defaultCap = 4L * 1024 * 1024 * 1024; // 4 GB default LRU cap
        string? raw = Environment.GetEnvironmentVariable("VOID_TRUEHD_CACHE_MAX_BYTES");
        if (long.TryParse(raw, out long parsed) && parsed >= 64L * 1024 * 1024)
        {
            return parsed;
        }
        return defaultCap;
    }

    internal static string ComputeTrueHdCacheKey(string sourcePath)
    {
        string fullPath = Path.GetFullPath(sourcePath);
        var info = new FileInfo(fullPath);
        string fingerprint = $"{fullPath}|{info.Length}|{info.LastWriteTimeUtc.Ticks}";
        byte[] hash = SHA256.HashData(Encoding.UTF8.GetBytes(fingerprint));
        return Convert.ToHexString(hash, 0, 16).ToLowerInvariant();
    }

    internal static bool TryFindCachedTrueHdOutput(string entryDir, out string decodedPath)
    {
        decodedPath = string.Empty;
        if (!Directory.Exists(entryDir)) return false;
        try
        {
            decodedPath = FindDecodedTrueHdOutput(entryDir);
            TouchLastAccess(entryDir);
            return true;
        }
        catch
        {
            return false;
        }
    }

    private static void TouchLastAccess(string entryDir)
    {
        try
        {
            string marker = Path.Combine(entryDir, ".last_access");
            File.WriteAllText(marker, DateTime.UtcNow.Ticks.ToString());
        }
        catch
        {
            // Best-effort LRU timestamp update
        }
    }

    private static (string DecodedPath, string CacheDir) EnsureTrueHdDecodedCached(
        string sourcePath,
        string truehddPath,
        out bool wasCacheHit)
    {
        string cacheRoot = ResolveTrueHdCacheRoot();
        Directory.CreateDirectory(cacheRoot);
        string key = ComputeTrueHdCacheKey(sourcePath);
        string finalDir = Path.Combine(cacheRoot, key);

        if (TryFindCachedTrueHdOutput(finalDir, out string cachedPath))
        {
            wasCacheHit = true;
            Console.Error.WriteLine($"[cavern-sidecar] TrueHD DAMF cache HIT (key={key})");
            return (cachedPath, finalDir);
        }

        wasCacheHit = false;
        string stagingDir = Path.Combine(cacheRoot, $".tmp-{key}-{Guid.NewGuid():N}");
        Directory.CreateDirectory(stagingDir);
        try
        {
            _ = DecodeTrueHdIntoDir(sourcePath, truehddPath, stagingDir);
            TouchLastAccess(stagingDir);

            try
            {
                Directory.Move(stagingDir, finalDir);
            }
            catch (IOException)
            {
                // Another concurrent preload/open may have committed finalDir first.
                TryDeleteDirectory(stagingDir);
            }
            catch (UnauthorizedAccessException)
            {
                TryDeleteDirectory(stagingDir);
            }

            if (!TryFindCachedTrueHdOutput(finalDir, out string committedPath))
            {
                throw new InvalidDataException("TrueHD cache commit succeeded but decoded output was missing.");
            }

            EnforceTrueHdCacheCap(cacheRoot, ResolveTrueHdCacheMaxBytes(), protectedDir: finalDir);
            Console.Error.WriteLine($"[cavern-sidecar] TrueHD DAMF cached atomically (key={key})");
            return (committedPath, finalDir);
        }
        catch
        {
            TryDeleteDirectory(stagingDir);
            throw;
        }
    }

    internal static void EnforceTrueHdCacheCap(string cacheRoot, long maxBytes, string? protectedDir)
    {
        try
        {
            if (!Directory.Exists(cacheRoot)) return;
            var entries = new List<(string Dir, long Bytes, DateTime LastAccessUtc)>();
            long totalBytes = 0;

            foreach (string dir in Directory.GetDirectories(cacheRoot))
            {
                string name = Path.GetFileName(dir);
                if (name.StartsWith(".tmp-", StringComparison.Ordinal))
                {
                    continue;
                }
                long bytes = ComputeDirectorySize(dir);
                string marker = Path.Combine(dir, ".last_access");
                DateTime accessed = File.Exists(marker)
                    ? File.GetLastWriteTimeUtc(marker)
                    : Directory.GetLastWriteTimeUtc(dir);
                entries.Add((dir, bytes, accessed));
                totalBytes += bytes;
            }

            if (totalBytes <= maxBytes) return;

            entries.Sort((a, b) => a.LastAccessUtc.CompareTo(b.LastAccessUtc));
            string? protectedFull = string.IsNullOrEmpty(protectedDir) ? null : Path.GetFullPath(protectedDir);
            foreach (var entry in entries)
            {
                if (totalBytes <= maxBytes) break;
                if (protectedFull is not null
                    && string.Equals(Path.GetFullPath(entry.Dir), protectedFull, StringComparison.OrdinalIgnoreCase))
                {
                    continue;
                }
                try
                {
                    Directory.Delete(entry.Dir, recursive: true);
                    totalBytes -= entry.Bytes;
                }
                catch
                {
                    // Skip busy cache directories
                }
            }
        }
        catch
        {
            // Best-effort LRU eviction
        }
    }

    private static long ComputeDirectorySize(string dir)
    {
        long total = 0;
        try
        {
            foreach (string file in Directory.EnumerateFiles(dir, "*", SearchOption.AllDirectories))
            {
                try { total += new FileInfo(file).Length; } catch { /* ignore */ }
            }
        }
        catch
        {
            // Ignore partial directory scans
        }
        return total;
    }

    internal static string[] GetTruehddCandidateNames(bool isWindows, bool isMacOs, Architecture arch)
    {
        if (isWindows)
        {
            return new[] { "truehdd-x86_64-pc-windows-msvc.exe", "truehdd.exe", "truehdd" };
        }
        if (isMacOs)
        {
            return arch == Architecture.Arm64
                ? new[] { "truehdd-aarch64-apple-darwin", "truehdd", "truehdd-x86_64-apple-darwin" }
                : new[] { "truehdd-x86_64-apple-darwin", "truehdd", "truehdd-aarch64-apple-darwin" };
        }
        return new[] { "truehdd-x86_64-unknown-linux-gnu", "truehdd" };
    }

    internal static string? ResolveTruehddPath()
    {
        string? explicitEnv = Environment.GetEnvironmentVariable("VOID_TRUEHDD_BIN");
        if (!string.IsNullOrWhiteSpace(explicitEnv) && File.Exists(explicitEnv))
        {
            return explicitEnv;
        }

        string[] sidecarNames = GetTruehddCandidateNames(
            OperatingSystem.IsWindows(),
            OperatingSystem.IsMacOS(),
            RuntimeInformation.ProcessArchitecture);

        var searchDirs = new List<string>();
        string? processDir = Path.GetDirectoryName(Environment.ProcessPath);
        if (!string.IsNullOrEmpty(processDir))
        {
            searchDirs.Add(processDir);
            searchDirs.Add(Path.GetFullPath(Path.Combine(processDir, "..", "Helpers")));
            searchDirs.Add(Path.GetFullPath(Path.Combine(processDir, "..", "Resources")));
        }
        if (!string.IsNullOrEmpty(AppContext.BaseDirectory)
            && !searchDirs.Contains(AppContext.BaseDirectory, StringComparer.Ordinal))
        {
            searchDirs.Add(AppContext.BaseDirectory);
        }

        foreach (string dir in searchDirs)
        {
            foreach (string name in sidecarNames)
            {
                string candidate = Path.Combine(dir, name);
                if (File.Exists(candidate)) return candidate;
            }
        }

        // Developer fallback: ~/.cargo/bin, Homebrew, /usr/local/bin, and PATH
        string exeName = OperatingSystem.IsWindows() ? "truehdd.exe" : "truehdd";
        string? home = Environment.GetEnvironmentVariable("HOME");
        if (string.IsNullOrEmpty(home))
        {
            home = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
        }
        if (!string.IsNullOrEmpty(home))
        {
            string cargoBin = Path.Combine(home, ".cargo", "bin", exeName);
            if (File.Exists(cargoBin)) return cargoBin;
        }

        if (!OperatingSystem.IsWindows())
        {
            foreach (string standardPath in new[] { "/opt/homebrew/bin/truehdd", "/usr/local/bin/truehdd" })
            {
                if (File.Exists(standardPath)) return standardPath;
            }
        }

        return FindExecutableOnPath(exeName);
    }

    private static string? ResolveFfmpegPath()
    {
        string exeName = OperatingSystem.IsWindows() ? "ffmpeg.exe" : "ffmpeg";
        string? processDir = Path.GetDirectoryName(Environment.ProcessPath);
        if (!string.IsNullOrEmpty(processDir))
        {
            string local = Path.Combine(processDir, exeName);
            if (File.Exists(local)) return local;
        }
        if (!OperatingSystem.IsWindows())
        {
            foreach (string standardPath in new[] { "/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg", "/usr/bin/ffmpeg" })
            {
                if (File.Exists(standardPath)) return standardPath;
            }
        }
        return FindExecutableOnPath(exeName);
    }

    private static string? FindExecutableOnPath(string exeName)
    {
        string? pathEnv = Environment.GetEnvironmentVariable("PATH");
        if (string.IsNullOrEmpty(pathEnv)) return null;
        foreach (string dir in pathEnv.Split(Path.PathSeparator, StringSplitOptions.RemoveEmptyEntries))
        {
            try
            {
                string candidate = Path.Combine(dir.Trim(), exeName);
                if (File.Exists(candidate)) return candidate;
            }
            catch
            {
                // Ignore malformed PATH entries
            }
        }
        return null;
    }

    private static void ExtractTrueHdElementaryStream(string containerPath, string outputThdPath)
    {
        var sw = Stopwatch.StartNew();

        // 1. Primary (zero external dependencies): pure-C# streaming Matroska EBML demuxer
        try
        {
            if (MatroskaTrueHdDemuxer.TryExtract(containerPath, outputThdPath)
                && FileContainsTrueHdSync(outputThdPath))
            {
                Console.Error.WriteLine(
                    $"[cavern-sidecar] extracted raw TrueHD stream via built-in Matroska demuxer ({new FileInfo(outputThdPath).Length} bytes) in {sw.ElapsedMilliseconds}ms");
                return;
            }
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"[cavern-sidecar] built-in Matroska demux note: {ex.Message}");
        }
        TryDeleteFile(outputThdPath);

        // 2. Secondary (zero external dependencies): Cavern.Format container reader (e.g. MP4 mlpa)
        bool extracted = false;
        try
        {
            using AudioReader containerReader = AudioReader.Open(containerPath);
            if (containerReader is AudioTrackReader trackReader)
            {
                var container = trackReader.Source;
                var track = container?.GetMainAudioTrack();
                if (container is not null && track is not null)
                {
                    try { container.Seek(0); } catch { /* ignore */ }
                    using var outFs = new FileStream(
                        outputThdPath,
                        FileMode.Create,
                        FileAccess.Write,
                        FileShare.None,
                        bufferSize: 256 * 1024,
                        FileOptions.SequentialScan);
                    while (track.IsNextBlockAvailable())
                    {
                        byte[] block = track.ReadNextBlock();
                        if (block is { Length: > 0 })
                        {
                            outFs.Write(block, 0, block.Length);
                        }
                    }
                    outFs.Flush();
                    extracted = outFs.Length > 0;
                }
            }
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"[cavern-sidecar] Cavern container demux note: {ex.Message}");
            extracted = false;
        }

        if (extracted && FileContainsTrueHdSync(outputThdPath))
        {
            Console.Error.WriteLine(
                $"[cavern-sidecar] extracted raw TrueHD stream via Cavern demuxer ({new FileInfo(outputThdPath).Length} bytes) in {sw.ElapsedMilliseconds}ms");
            return;
        }

        // 3. Optional last-resort fallback: ffmpeg if installed on the system (never required)
        TryDeleteFile(outputThdPath);
        string? ffmpegPath = ResolveFfmpegPath();
        if (string.IsNullOrEmpty(ffmpegPath))
        {
            throw new InvalidDataException(
                "Could not extract a valid TrueHD elementary stream from the container.");
        }

        var psi = new ProcessStartInfo
        {
            FileName = ffmpegPath,
            UseShellExecute = false,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            CreateNoWindow = true,
        };
        psi.ArgumentList.Add("-y");
        psi.ArgumentList.Add("-v");
        psi.ArgumentList.Add("error");
        psi.ArgumentList.Add("-i");
        psi.ArgumentList.Add(containerPath);
        psi.ArgumentList.Add("-map");
        psi.ArgumentList.Add("0:a:0");
        psi.ArgumentList.Add("-c:a");
        psi.ArgumentList.Add("copy");
        psi.ArgumentList.Add("-f");
        psi.ArgumentList.Add("truehd");
        psi.ArgumentList.Add(outputThdPath);

        RunExternalProcess(psi, "ffmpeg", GetTrueHdTimeoutMs());
        if (!File.Exists(outputThdPath) || new FileInfo(outputThdPath).Length == 0)
        {
            throw new InvalidDataException("ffmpeg extracted 0 bytes from TrueHD container.");
        }
        Console.Error.WriteLine(
            $"[cavern-sidecar] extracted raw TrueHD stream via optional ffmpeg fallback ({new FileInfo(outputThdPath).Length} bytes) in {sw.ElapsedMilliseconds}ms");
    }

    private static void RunTruehddDecode(string truehddPath, string rawThdPath, string masterPrefix)
    {
        var sw = Stopwatch.StartNew();
        var psi = new ProcessStartInfo
        {
            FileName = truehddPath,
            UseShellExecute = false,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            CreateNoWindow = true,
        };
        psi.ArgumentList.Add("decode");
        psi.ArgumentList.Add("--output-path");
        psi.ArgumentList.Add(masterPrefix);
        psi.ArgumentList.Add(rawThdPath);

        RunExternalProcess(psi, "truehdd", GetTrueHdTimeoutMs());
        Console.Error.WriteLine($"[cavern-sidecar] truehdd decoded DAMF master in {sw.ElapsedMilliseconds}ms");
    }

    private static int GetTrueHdTimeoutMs()
    {
        string? raw = Environment.GetEnvironmentVariable("VOID_TRUEHD_TIMEOUT_SECS");
        if (int.TryParse(raw, out int secs))
        {
            return Math.Clamp(secs, 15, 600) * 1000;
        }
        return 90_000;
    }

    private static void RunExternalProcess(ProcessStartInfo psi, string toolName, int timeoutMs)
    {
        using var proc = Process.Start(psi)
            ?? throw new InvalidOperationException($"Failed to start '{toolName}'.");
        var stdoutTask = proc.StandardOutput.ReadToEndAsync();
        var stderrTask = proc.StandardError.ReadToEndAsync();
        if (!proc.WaitForExit(timeoutMs))
        {
            try { proc.Kill(entireProcessTree: true); } catch { /* ignore */ }
            throw new TimeoutException($"'{toolName}' timed out after {timeoutMs / 1000}s.");
        }
        // Ensure async pipe readers flush completely after process exit.
        proc.WaitForExit();
        string stderr = stderrTask.GetAwaiter().GetResult().Trim();
        string stdout = stdoutTask.GetAwaiter().GetResult().Trim();
        if (proc.ExitCode != 0)
        {
            string detail = !string.IsNullOrEmpty(stderr) ? stderr : stdout;
            throw new InvalidOperationException(
                string.IsNullOrEmpty(detail)
                    ? $"'{toolName}' failed with exit code {proc.ExitCode}."
                    : $"'{toolName}' failed (exit {proc.ExitCode}): {detail}");
        }
    }

    private static string FindDecodedTrueHdOutput(string workDir)
    {
        string directAtmos = Path.Combine(workDir, "master.atmos");
        if (File.Exists(directAtmos)) return directAtmos;

        string[] segmentedAtmos = Directory.GetFiles(workDir, "master*.atmos");
        Array.Sort(segmentedAtmos, StringComparer.Ordinal);
        if (segmentedAtmos.Length > 0) return segmentedAtmos[0];

        string directCaf = Path.Combine(workDir, "master.caf");
        if (File.Exists(directCaf)) return directCaf;

        string[] segmentedCaf = Directory.GetFiles(workDir, "master*.caf");
        Array.Sort(segmentedCaf, StringComparer.Ordinal);
        if (segmentedCaf.Length > 0) return segmentedCaf[0];

        throw new InvalidDataException("truehdd decode completed but produced no .atmos or .caf output.");
    }

    private static bool FileContainsTrueHdSync(string path)
    {
        try
        {
            using var fs = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.Read);
            int cap = (int)Math.Min(fs.Length, 64 * 1024);
            if (cap < 8) return false;
            byte[] buf = new byte[cap];
            int n = fs.Read(buf, 0, cap);
            for (int i = 0; i + 4 <= n; i++)
            {
                if (buf[i] == 0xF8 && buf[i + 1] == 0x72 && buf[i + 2] == 0x6F
                    && (buf[i + 3] == 0xBA || buf[i + 3] == 0xBB))
                {
                    return true;
                }
            }
            return false;
        }
        catch
        {
            return false;
        }
    }

    private static string CreateTempWorkDir()
    {
        string dir = Path.Combine(Path.GetTempPath(), $"void-truehd-{Guid.NewGuid():N}");
        Directory.CreateDirectory(dir);
        lock (TempDirsLock)
        {
            ActiveTempDirs.Add(dir);
        }
        return dir;
    }

    private static void TryDeleteDirectory(string? dir)
    {
        if (string.IsNullOrEmpty(dir)) return;
        lock (TempDirsLock)
        {
            ActiveTempDirs.Remove(dir);
        }
        try
        {
            if (Directory.Exists(dir))
            {
                Directory.Delete(dir, recursive: true);
            }
        }
        catch
        {
            // Ignore temp cleanup races
        }
    }

    private static void CleanupAllTempDirs()
    {
        string[] dirs;
        lock (TempDirsLock)
        {
            dirs = ActiveTempDirs.ToArray();
            ActiveTempDirs.Clear();
        }
        foreach (string dir in dirs)
        {
            try
            {
                if (Directory.Exists(dir))
                {
                    Directory.Delete(dir, recursive: true);
                }
            }
            catch
            {
                // Ignore shutdown cleanup races
            }
        }
    }

    private static bool FileStartsWithTrueHdSync(string path)
    {
        try
        {
            using var fs = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.Read);
            return StreamStartsWithTrueHdSync(fs);
        }
        catch
        {
            return false;
        }
    }

    private static bool StreamStartsWithTrueHdSync(Stream stream)
    {
        if (!stream.CanSeek)
        {
            return false;
        }
        long savedPos = stream.Position;
        try
        {
            Span<byte> head = stackalloc byte[12];
            int n = stream.Read(head);
            return n >= 8 && IsTrueHdOrMlpSync(head);
        }
        finally
        {
            stream.Position = savedPos;
        }
    }

    private static bool IsTrueHdOrMlpSync(ReadOnlySpan<byte> data)
    {
        // Major syncword at offset 4: 0xF8 0x72 0x6F 0xBA (TrueHD / FBA) or 0xBB (MLP / FBB)
        return data.Length >= 8
            && data[4] == 0xF8
            && data[5] == 0x72
            && data[6] == 0x6F
            && (data[7] == 0xBA || data[7] == 0xBB);
    }

    public void BeginChunkedInput(long expectedBytes)
    {
        Close();
        // Use a temporary file in OS temp dir for chunked streaming so large
        // Atmos tracks never sit fully resident in C# managed heap RAM.
        _tempChunkPath = Path.Combine(Path.GetTempPath(), $"void-cavern-{Guid.NewGuid():N}.bin");
        _ownedStream = new FileStream(
            _tempChunkPath,
            FileMode.Create,
            FileAccess.ReadWrite,
            FileShare.None,
            bufferSize: 64 * 1024,
            FileOptions.SequentialScan);
        if (expectedBytes > 0 && expectedBytes <= 2L * 1024 * 1024 * 1024)
        {
            _ownedStream.SetLength(expectedBytes);
            _ownedStream.Position = 0;
        }
    }

    public void AppendChunk(ReadOnlySpan<byte> data)
    {
        if (_ownedStream is null)
        {
            throw new InvalidOperationException("No active chunked stream; send OPEN_CHUNK_START first.");
        }
        _ownedStream.Write(data);
    }

    public (int SampleRate, ushort Channels, bool HasObjects, ushort ObjectCount, long TotalSamples) FinishChunkedInput()
    {
        if (_ownedStream is null)
        {
            throw new InvalidOperationException("No active chunked stream to finalize.");
        }
        _ownedStream.Flush();
        _ownedStream.Position = 0;

        var stream = _ownedStream;
        var tempPath = _tempChunkPath;
        _ownedStream = null;
        _tempChunkPath = null;

        if (!string.IsNullOrEmpty(tempPath) && IsTrueHdSourcePath(tempPath))
        {
            stream.Dispose();
            return OpenTrueHdViaTruehdd(tempPath, extraTempFile: tempPath);
        }

        try
        {
            var reader = AudioReader.Open(stream);
            if (reader is MeridianLosslessPackingReader && !string.IsNullOrEmpty(tempPath))
            {
                reader.Dispose();
                stream.Dispose();
                return OpenTrueHdViaTruehdd(tempPath, extraTempFile: tempPath);
            }
            return InitializeReader(reader, ownedStream: stream, tempPath: tempPath, tempWorkDir: null);
        }
        catch
        {
            stream.Dispose();
            TryDeleteFile(tempPath);
            throw;
        }
    }

    private (int SampleRate, ushort Channels, bool HasObjects, ushort ObjectCount, long TotalSamples) InitializeReader(
        AudioReader reader,
        Stream? ownedStream,
        string? tempPath,
        string? tempWorkDir,
        bool workDirIsCached = false)
    {
        try
        {
            reader.ReadHeader();
            var renderer = reader.GetRenderer();

            // Some containerized MP4/M4A (E-AC-3) or Matroska (TrueHD/E-AC-3) streams
            // opened via AudioTrackReader leave renderer.Objects empty. Extract verified
            // elementary stream frames into EnhancedAC3Reader or MeridianLosslessPackingReader.
            if ((renderer.Objects is null || renderer.Objects.Count == 0) && reader is AudioTrackReader trackReader)
            {
                string? sourcePath = reader.Path;
                var esTemp = Path.Combine(Path.GetTempPath(), $"void-cavern-es-{Guid.NewGuid():N}.bin");
                var esStream = new FileStream(
                    esTemp,
                    FileMode.Create,
                    FileAccess.ReadWrite,
                    FileShare.None,
                    bufferSize: 64 * 1024,
                    FileOptions.SequentialScan);
                bool extractedTrueHd = false;
                try
                {
                    var container = trackReader.Source;
                    var track = container?.GetMainAudioTrack();
                    if (container is not null && track is not null)
                    {
                        try { container.Seek(0); } catch { /* ignore */ }
                        while (track.IsNextBlockAvailable())
                        {
                            byte[] block = track.ReadNextBlock();
                            if (block is not { Length: >= 8 }) continue;
                            if (block[0] == 0x0B && block[1] == 0x77)
                            {
                                esStream.Write(block, 0, block.Length);
                            }
                            else if (IsTrueHdOrMlpSync(block) || extractedTrueHd)
                            {
                                extractedTrueHd = true;
                                esStream.Write(block, 0, block.Length);
                            }
                        }
                    }

                    // Fallback: scan MP4 mdat box(es) strictly for validated E-AC-3 syncframes (0x0B 0x77).
                    if (esStream.Length == 0)
                    {
                        if (ownedStream is not null && ownedStream.CanSeek)
                        {
                            ownedStream.Position = 0;
                            ExtractValidatedEc3FromMp4(ownedStream, esStream);
                        }
                        else if (!string.IsNullOrEmpty(sourcePath) && File.Exists(sourcePath))
                        {
                            using var srcFs = new FileStream(
                                sourcePath,
                                FileMode.Open,
                                FileAccess.Read,
                                FileShare.Read,
                                bufferSize: 64 * 1024,
                                FileOptions.SequentialScan);
                            ExtractValidatedEc3FromMp4(srcFs, esStream);
                        }
                    }

                    esStream.Flush();
                    if (esStream.Length == 0)
                    {
                        throw new InvalidDataException("Container did not yield any valid E-AC-3 or TrueHD frames.");
                    }
                    esStream.Position = 0;

                    reader.Dispose();
                    ownedStream?.Dispose();
                    TryDeleteFile(tempPath);

                    reader = extractedTrueHd
                        ? new MeridianLosslessPackingReader(esStream)
                        : new EnhancedAC3Reader(esStream);
                    ownedStream = esStream;
                    tempPath = esTemp;
                    reader.ReadHeader();
                    renderer = reader.GetRenderer();
                }
                catch
                {
                    esStream.Dispose();
                    TryDeleteFile(esTemp);
                    throw;
                }
            }

            if (renderer.Objects is null || renderer.Objects.Count == 0)
            {
                throw new InvalidDataException("Cavern decoded 0 audio objects/channels from the stream.");
            }

            // Configure Listener channel layout BEFORE creating Listener so
            // HeadphoneVirtualizer / channel buffers initialize cleanly at 48 kHz.
            ApplyStaticChannelLayout(_mode);

            int sr = reader.SampleRate >= 44100 ? reader.SampleRate : DefaultSampleRate;
            float mixHeadroom = _mode == RenderMode.Layout714 ? 1.0f : ObjectMixHeadroom;
            var listener = new Listener(false)
            {
                SampleRate = sr,
                UpdateRate = UpdateRate,
                MaximumSources = 128,
                Range = 1000f,
                Volume = _dialnormGain * mixHeadroom,
                LFEVolume = _lfeGain * mixHeadroom,
                Normalizer = 0f,
            };

            _reader = reader;
            _renderer = renderer;
            _listener = listener;
            _ownedStream = ownedStream;
            _tempChunkPath = tempPath;
            _tempWorkDir = tempWorkDir;
            _tempWorkDirIsCached = workDirIsCached;
            _sampleRate = listener.SampleRate;
            _totalSamples = reader.Length;
            _samplesRendered = 0;

            ConfigureListener(listener, renderer);

            ushort outChannels = (ushort)(_mode == RenderMode.Layout714 ? 12 : 2);
            int objCount = renderer.Objects.Count;
            Console.Error.WriteLine(
                $"[cavern-sidecar] opened stream: sr={_sampleRate}Hz, objects={objCount}, hasObjects={renderer.HasObjects}, len={_totalSamples}, renderCh={Listener.Channels.Length}, outCh={outChannels}, mode={_mode}");
            return (
                _sampleRate,
                outChannels,
                renderer.HasObjects,
                (ushort)Math.Clamp(objCount, 0, ushort.MaxValue),
                _totalSamples);
        }
        catch
        {
            reader.Dispose();
            ownedStream?.Dispose();
            TryDeleteFile(tempPath);
            if (!workDirIsCached)
            {
                TryDeleteDirectory(tempWorkDir);
            }
            throw;
        }
    }

    private static void ApplyStaticChannelLayout(RenderMode mode)
    {
        switch (mode)
        {
            case RenderMode.Binaural:
                Listener.ReplaceChannels(2);
                Listener.HeadphoneVirtualizer = true;
                break;

            case RenderMode.Speaker:
            case RenderMode.Layout714:
                Listener.HeadphoneVirtualizer = false;
                // Render into a discrete 7.1.4 Dolby Atmos spatial bed (12 channels).
                Listener.ReplaceChannels(12);
                break;

            case RenderMode.Stereo:
            default:
                Listener.HeadphoneVirtualizer = false;
                Listener.ReplaceChannels(2);
                break;
        }
    }

    private void ConfigureListener(Listener listener, Renderer renderer)
    {
        listener.DetachAllSources();
        float mixHeadroom = _mode == RenderMode.Layout714 ? 1.0f : ObjectMixHeadroom;
        listener.Volume = _dialnormGain * mixHeadroom;
        listener.LFEVolume = _lfeGain * mixHeadroom;
        ApplyStaticChannelLayout(_mode);
        listener.AttachSources(renderer.Objects);
    }

    public void Seek(long samplePosition)
    {
        if (_reader is null)
        {
            throw new InvalidOperationException("No active stream.");
        }
        long clamped = Math.Max(0, samplePosition);
        if (_totalSamples > 0)
        {
            clamped = Math.Min(clamped, _totalSamples);
        }
        _reader.Seek(clamped);
        _samplesRendered = clamped;
    }

    /// <summary>
    /// Renders up to <paramref name="requestedFrames"/> stereo float32 frames
    /// and returns a slice of <see cref="_pcmWireScratch"/> containing little-endian
    /// interleaved L/R float32 bytes. Returns an empty span on EOF.
    /// </summary>
    public ReadOnlySpan<byte> ReadPcmBytes(int requestedFrames)
    {
        if (_listener is null || _reader is null)
        {
            return ReadOnlySpan<byte>.Empty;
        }
        if (_totalSamples > 0 && _samplesRendered >= _totalSamples)
        {
            return ReadOnlySpan<byte>.Empty;
        }

        int blocks = Math.Clamp((requestedFrames + UpdateRate - 1) / UpdateRate, 1, 8);
        int maxFrames = blocks * UpdateRate;
        if (_totalSamples > 0)
        {
            long remaining = _totalSamples - _samplesRendered;
            if (remaining <= 0)
            {
                return ReadOnlySpan<byte>.Empty;
            }
            if (remaining < maxFrames)
            {
                maxFrames = (int)remaining;
            }
        }

        int outChannels = _mode == RenderMode.Layout714 ? 12 : 2;
        EnsureScratchCapacity(maxFrames, outChannels);

        int framesWritten = 0;
        while (framesWritten < maxFrames)
        {
            float[] rendered = _listener.Render();
            if (rendered is null || rendered.Length == 0)
            {
                break;
            }

            // Always read live Listener.Channels.Length so channel count can never desync.
            int channels = Math.Max(1, Listener.Channels.Length);
            int renderedFrames = rendered.Length / channels;
            int toCopy = Math.Min(renderedFrames, maxFrames - framesWritten);
            if (toCopy <= 0)
            {
                break;
            }

            if (outChannels == 12)
            {
                WriteDiscrete714(rendered, channels, _stereoScratch, framesWritten, toCopy);
            }
            else if (channels == 2)
            {
                int dstBase = framesWritten * 2;
                int count = toCopy * 2;
                for (int i = 0; i < count; i++)
                {
                    _stereoScratch[dstBase + i] = SanitizeSample(rendered[i]);
                }
            }
            else
            {
                DownmixSpatialToStereo(rendered, channels, _stereoScratch, framesWritten, toCopy);
            }

            framesWritten += toCopy;
            _samplesRendered += toCopy;
        }

        if (framesWritten == 0)
        {
            return ReadOnlySpan<byte>.Empty;
        }

        int floatCount = framesWritten * outChannels;
        int byteCount = floatCount * sizeof(float);
        var wire = _pcmWireScratch.AsSpan(0, byteCount);
        for (int i = 0; i < floatCount; i++)
        {
            BinaryPrimitives.WriteSingleLittleEndian(wire.Slice(i * 4, 4), _stereoScratch[i]);
        }
        return wire;
    }

    /// <summary>
    /// Maps Cavern's 12-channel 7.1.4 bed (L, R, C, LFE, RL, RR, SL, SR, TFL, TFR, TRL, TRR)
    /// to the exact standard Dolby Atmos 7.1.4 / Apple kAudioChannelLayoutTag_Atmos_7_1_4 order:
    /// [0] FL, [1] FR, [2] FC, [3] LFE, [4] SL, [5] SR, [6] RL, [7] RR, [8] TFL, [9] TFR, [10] TRL, [11] TRR.
    /// Preserves full 24-bit dynamic range without premature hard-clipping.
    /// </summary>
    private static void WriteDiscrete714(
        float[] src,
        int ch,
        float[] dst,
        int dstFrameOffset,
        int frames)
    {
        for (int i = 0; i < frames; i++)
        {
            int s = i * ch;
            int d = (dstFrameOffset + i) * 12;
            dst[d + 0] = SanitizeFinite(src[s]);
            dst[d + 1] = ch > 1 ? SanitizeFinite(src[s + 1]) : dst[d + 0];
            dst[d + 2] = ch > 2 ? SanitizeFinite(src[s + 2]) : 0.0f;
            dst[d + 3] = ch > 3 ? SanitizeFinite(src[s + 3]) : 0.0f;
            // Cavern 12ch places RL/RR at [4,5] and SL/SR at [6,7]; swap to standard Atmos 7.1.4 [SL,SR,RL,RR].
            dst[d + 4] = ch > 6 ? SanitizeFinite(src[s + 6]) : 0.0f;
            dst[d + 5] = ch > 7 ? SanitizeFinite(src[s + 7]) : 0.0f;
            dst[d + 6] = ch > 4 ? SanitizeFinite(src[s + 4]) : 0.0f;
            dst[d + 7] = ch > 5 ? SanitizeFinite(src[s + 5]) : 0.0f;
            dst[d + 8] = ch > 8 ? SanitizeFinite(src[s + 8]) : 0.0f;
            dst[d + 9] = ch > 9 ? SanitizeFinite(src[s + 9]) : 0.0f;
            dst[d + 10] = ch > 10 ? SanitizeFinite(src[s + 10]) : 0.0f;
            dst[d + 11] = ch > 11 ? SanitizeFinite(src[s + 11]) : 0.0f;
        }
    }

    /// <summary>
    /// Transparent soft peak limiter: strictly linear for |s| &lt;= 0.90, then
    /// smooth tanh knee asymptoting cleanly to 0.985 so summed 16-object transients
    /// and LFE hits never hard-clip.
    /// </summary>
    internal static float SoftLimitSample(float s)
    {
        if (!float.IsFinite(s)) return 0.0f;
        const float knee = 0.90f;
        const float headroom = 0.085f;
        float abs = MathF.Abs(s);
        if (abs <= knee)
        {
            return s;
        }
        float sign = s < 0.0f ? -1.0f : 1.0f;
        return sign * (knee + headroom * MathF.Tanh((abs - knee) / headroom));
    }

    private static float SanitizeFinite(float s) => float.IsFinite(s) ? s : 0.0f;

    private static float SanitizeSample(float s) => SoftLimitSample(s);

    private void EnsureScratchCapacity(int frames, int outChannels)
    {
        int floatsNeeded = frames * outChannels;
        if (_stereoScratch.Length < floatsNeeded)
        {
            _stereoScratch = new float[floatsNeeded];
        }
        int bytesNeeded = floatsNeeded * sizeof(float);
        if (_pcmWireScratch.Length < bytesNeeded)
        {
            _pcmWireScratch = new byte[bytesNeeded];
        }
    }

    /// <summary>
    /// Folds a 7.1.4 (12-channel) or multi-channel bed into a spatially widened
    /// 2-speaker stereo output with preserved LFE and height cues.
    /// Channel order for 7.1.4: L, R, C, LFE, RL, RR, SL, SR, TFL, TFR, TRL, TRR.
    /// </summary>
    private static void DownmixSpatialToStereo(
        float[] src,
        int ch,
        float[] dst,
        int dstFrameOffset,
        int frames)
    {
        const float centerGain = 0.70710678f;
        const float lfeGain = 0.50f;
        const float sideGain = 0.78f;
        const float rearGain = 0.65f;
        const float topFrontGain = 0.55f;
        const float topRearGain = 0.45f;
        const float crossFeed = -0.12f; // Subtle opposite-ear cancellation for speaker width

        for (int i = 0; i < frames; i++)
        {
            int s = i * ch;
            float l = SanitizeFinite(src[s]);
            float r = ch > 1 ? SanitizeFinite(src[s + 1]) : l;

            if (ch >= 3)
            {
                float c = SanitizeFinite(src[s + 2]) * centerGain;
                l += c;
                r += c;
            }
            if (ch >= 4)
            {
                float lfe = SanitizeFinite(src[s + 3]) * lfeGain;
                l += lfe;
                r += lfe;
            }
            if (ch >= 6)
            {
                float rl = SanitizeFinite(src[s + 4]) * rearGain;
                float rr = SanitizeFinite(src[s + 5]) * rearGain;
                l += rl + rr * crossFeed;
                r += rr + rl * crossFeed;
            }
            if (ch >= 8)
            {
                float sl = SanitizeFinite(src[s + 6]) * sideGain;
                float sr = SanitizeFinite(src[s + 7]) * sideGain;
                l += sl + sr * crossFeed;
                r += sr + sl * crossFeed;
            }
            if (ch >= 10)
            {
                l += SanitizeFinite(src[s + 8]) * topFrontGain;
                r += SanitizeFinite(src[s + 9]) * topFrontGain;
            }
            if (ch >= 12)
            {
                l += SanitizeFinite(src[s + 10]) * topRearGain;
                r += SanitizeFinite(src[s + 11]) * topRearGain;
            }

            int d = (dstFrameOffset + i) * 2;
            dst[d] = SoftLimitSample(l);
            dst[d + 1] = SoftLimitSample(r);
        }
    }

    public void Close()
    {
        _listener?.DetachAllSources();
        _listener = null;
        _renderer = null;

        if (_reader is not null)
        {
            try { _reader.Dispose(); } catch { /* ignore cleanup errors */ }
            _reader = null;
        }

        if (_ownedStream is not null)
        {
            try { _ownedStream.Dispose(); } catch { /* ignore */ }
            _ownedStream = null;
        }

        TryDeleteFile(_tempChunkPath);
        _tempChunkPath = null;
        if (!_tempWorkDirIsCached)
        {
            TryDeleteDirectory(_tempWorkDir);
        }
        _tempWorkDir = null;
        _tempWorkDirIsCached = false;
        _samplesRendered = 0;
        _totalSamples = 0;
    }

    /// <summary>
    /// Scans MP4 <c>mdat</c> box payloads and extracts ONLY validated E-AC-3
    /// syncframes (<c>0x0B 0x77</c>, <c>bsid &gt; 10</c>) with verified frame lengths,
    /// preventing non-audio or cover-art bytes inside <c>mdat</c> from corrupting
    /// <see cref="EnhancedAC3Reader"/>.
    /// </summary>
    private static void ExtractValidatedEc3FromMp4(Stream src, Stream dst)
    {
        byte[] boxHeader = new byte[16];
        long fileLen = src.Length;

        while (src.Position + 8 <= fileLen)
        {
            long boxStart = src.Position;
            int n = src.Read(boxHeader, 0, 8);
            if (n < 8) break;

            uint size32 = BinaryPrimitives.ReadUInt32BigEndian(boxHeader.AsSpan(0, 4));
            uint type = BinaryPrimitives.ReadUInt32BigEndian(boxHeader.AsSpan(4, 4));
            long headerSize = 8;
            long boxSize = size32;

            if (size32 == 1)
            {
                if (src.Read(boxHeader, 8, 8) < 8) break;
                boxSize = (long)BinaryPrimitives.ReadUInt64BigEndian(boxHeader.AsSpan(8, 8));
                headerSize = 16;
            }
            else if (size32 == 0)
            {
                boxSize = fileLen - boxStart;
            }

            if (boxSize < headerSize || boxStart + boxSize > fileLen) break;

            // 'mdat' = 0x6D646174
            if (type == 0x6D646174u)
            {
                long payloadStart = boxStart + headerSize;
                long payloadEnd = boxStart + boxSize;
                ExtractEc3SyncFramesFromRange(src, payloadStart, payloadEnd, dst);
            }

            src.Position = boxStart + boxSize;
        }
    }

    private static void ExtractEc3SyncFramesFromRange(Stream src, long start, long end, Stream dst)
    {
        const int maxFrameBytes = 8192;
        byte[] frameBuf = new byte[maxFrameBytes];
        byte[] probe = new byte[8];
        long pos = start;

        while (pos + 8 <= end)
        {
            src.Position = pos;
            if (src.Read(probe, 0, 8) < 8) break;

            if (probe[0] != 0x0B || probe[1] != 0x77)
            {
                pos++;
                continue;
            }

            int bsid = (probe[5] >> 3) & 0x1F;
            int frameBytes = 0;
            if (bsid > 10 && bsid <= 16)
            {
                // E-AC-3 frame size: (frmsiz + 1) * 2 bytes
                int frmsiz = ((probe[2] & 0x07) << 8) | probe[3];
                frameBytes = (frmsiz + 1) * 2;
            }

            if (frameBytes < 8 || frameBytes > maxFrameBytes || pos + frameBytes > end)
            {
                pos++;
                continue;
            }

            // Confirm next byte boundary is either another 0x0B 0x77 syncword or end of mdat
            if (pos + frameBytes + 2 <= end)
            {
                src.Position = pos + frameBytes;
                int b0 = src.ReadByte();
                int b1 = src.ReadByte();
                if (b0 != 0x0B || b1 != 0x77)
                {
                    pos++;
                    continue;
                }
            }

            src.Position = pos;
            int totalRead = 0;
            while (totalRead < frameBytes)
            {
                int r = src.Read(frameBuf, totalRead, frameBytes - totalRead);
                if (r <= 0) break;
                totalRead += r;
            }
            if (totalRead == frameBytes)
            {
                dst.Write(frameBuf, 0, frameBytes);
                pos += frameBytes;
            }
            else
            {
                break;
            }
        }
    }

    private static void TryDeleteFile(string? path)
    {
        if (string.IsNullOrEmpty(path)) return;
        try
        {
            if (File.Exists(path)) File.Delete(path);
        }
        catch
        {
            // Ignore temp cleanup races
        }
    }

    public void Dispose() => Close();
}

internal static class Program
{
    private const int MaxPayloadBytes = 16 * 1024 * 1024; // 16 MiB safety cap per frame

    public static int Main(string[] args)
    {
        // Capture the raw binary stdout pipe FIRST, then redirect ALL Console.Out
        // writes (including any Cavern / Cavern.Format diagnostics) to Console.Error
        // so not a single non-protocol byte can ever corrupt binary PCM frames.
        using var output = Console.OpenStandardOutput();
        Console.SetOut(Console.Error);

        if (args.Length > 0 && args[0] == "--self-test")
        {
            return RunSelfTest();
        }
        if (args.Length >= 2 && args[0] == "--preload")
        {
            try
            {
                DecoderSession.PreloadTrueHd(args[1]);
                return 0;
            }
            catch (Exception ex)
            {
                Console.Error.WriteLine($"[cavern-sidecar] preload note: {ex.Message}");
                return 0;
            }
        }

        using var input = Console.OpenStandardInput();
        using var session = new DecoderSession();

        byte[] header = new byte[5];
        byte[] payloadBuf = new byte[64 * 1024];

        try
        {
            while (ReadExact(input, header, 5))
            {
                var cmd = (CommandType)header[0];
                uint payloadLen = BinaryPrimitives.ReadUInt32LittleEndian(header.AsSpan(1, 4));
                if (payloadLen > MaxPayloadBytes)
                {
                    WriteError(output, $"Frame payload too large: {payloadLen} bytes.");
                    return 2;
                }

                if (payloadLen > payloadBuf.Length)
                {
                    payloadBuf = new byte[payloadLen];
                }

                if (payloadLen > 0 && !ReadExact(input, payloadBuf, (int)payloadLen))
                {
                    break;
                }

                var payload = payloadBuf.AsSpan(0, (int)payloadLen);

                try
                {
                    switch (cmd)
                    {
                        case CommandType.Ping:
                            WriteFrame(output, ResponseType.Pong, ReadOnlySpan<byte>.Empty);
                            break;

                        case CommandType.SetMode:
                        {
                            if (payload.Length < 1)
                            {
                                WriteError(output, "SET_MODE requires at least 1 byte.");
                                break;
                            }
                            var mode = (RenderMode)payload[0];
                            float lfeGain = payload.Length >= 5
                                ? BinaryPrimitives.ReadSingleLittleEndian(payload.Slice(1, 4))
                                : 1.0f;
                            float dialnormGain = payload.Length >= 9
                                ? BinaryPrimitives.ReadSingleLittleEndian(payload.Slice(5, 4))
                                : 1.0f;
                            session.SetMode(mode, lfeGain, dialnormGain);
                            WriteFrame(output, ResponseType.Ok, ReadOnlySpan<byte>.Empty);
                            break;
                        }

                        case CommandType.OpenPath:
                        {
                            string path = Encoding.UTF8.GetString(payload);
                            var meta = session.OpenPath(path);
                            WriteMetadata(output, meta);
                            break;
                        }

                        case CommandType.OpenChunkStart:
                        {
                            long expected = payload.Length >= 8
                                ? BinaryPrimitives.ReadInt64LittleEndian(payload.Slice(0, 8))
                                : 0;
                            session.BeginChunkedInput(expected);
                            WriteFrame(output, ResponseType.Ok, ReadOnlySpan<byte>.Empty);
                            break;
                        }

                        case CommandType.OpenChunkData:
                        {
                            session.AppendChunk(payload);
                            WriteFrame(output, ResponseType.Ok, ReadOnlySpan<byte>.Empty);
                            break;
                        }

                        case CommandType.OpenChunkEnd:
                        {
                            var meta = session.FinishChunkedInput();
                            WriteMetadata(output, meta);
                            break;
                        }

                        case CommandType.Seek:
                        {
                            if (payload.Length < 8)
                            {
                                WriteError(output, "SEEK requires an 8-byte little-endian sample index.");
                                break;
                            }
                            long samplePos = BinaryPrimitives.ReadInt64LittleEndian(payload.Slice(0, 8));
                            session.Seek(samplePos);
                            WriteFrame(output, ResponseType.Ok, ReadOnlySpan<byte>.Empty);
                            break;
                        }

                        case CommandType.ReadFrames:
                        {
                            int requested = payload.Length >= 4
                                ? (int)BinaryPrimitives.ReadUInt32LittleEndian(payload.Slice(0, 4))
                                : 4096;
                            var pcm = session.ReadPcmBytes(requested);
                            if (pcm.IsEmpty)
                            {
                                WriteFrame(output, ResponseType.Eof, ReadOnlySpan<byte>.Empty);
                            }
                            else
                            {
                                WriteFrame(output, ResponseType.Pcm, pcm);
                            }
                            break;
                        }

                        case CommandType.Stop:
                            session.Close();
                            WriteFrame(output, ResponseType.Ok, ReadOnlySpan<byte>.Empty);
                            break;

                        case CommandType.Shutdown:
                            session.Close();
                            WriteFrame(output, ResponseType.Ok, ReadOnlySpan<byte>.Empty);
                            return 0;

                        default:
                            WriteError(output, $"Unknown command opcode: 0x{(byte)cmd:X2}");
                            break;
                    }
                }
                catch (Exception ex)
                {
                    Console.Error.WriteLine($"[cavern-sidecar] command 0x{(byte)cmd:X2} failed: {ex.Message}");
                    WriteError(output, ex.Message);
                }
            }
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"[cavern-sidecar] fatal error: {ex}");
            return 1;
        }

        return 0;
    }

    private static int RunSelfTest()
    {
        try
        {
            const int sr = 48000;
            const int updateRate = 1024;
            float[] sine = new float[updateRate * 2];
            for (int i = 0; i < sine.Length; i++)
            {
                sine[i] = MathF.Sin(2.0f * MathF.PI * 1000.0f * i / sr) * 0.5f;
            }
            var clip = new Clip(sine, 1, sr);

            foreach (bool virtualizer in new[] { false, true })
            {
                Listener.ReplaceChannels(2);
                Listener.HeadphoneVirtualizer = virtualizer;
                var listener = new Listener(false)
                {
                    SampleRate = sr,
                    UpdateRate = updateRate,
                    MaximumSources = 128,
                    Range = 1000f,
                    Normalizer = 0f,
                };
                var src = new Source
                {
                    Clip = clip,
                    Position = new System.Numerics.Vector3(0, 0, 1),
                    Volume = 1.0f,
                };
                listener.AttachSource(src);
                float[] rendered = listener.Render();
                listener.DetachAllSources();

                if (rendered is null || rendered.Length != updateRate * Listener.Channels.Length)
                {
                    Console.Error.WriteLine(
                        $"[cavern-sidecar] self-test FAILED (virtualizer={virtualizer}): unexpected length {rendered?.Length ?? 0}");
                    return 1;
                }

                float peak = 0f;
                foreach (float sample in rendered)
                {
                    if (!float.IsFinite(sample))
                    {
                        Console.Error.WriteLine(
                            $"[cavern-sidecar] self-test FAILED (virtualizer={virtualizer}): non-finite sample");
                        return 1;
                    }
                    peak = MathF.Max(peak, MathF.Abs(sample));
                }
                if (peak < 0.01f || peak > 4.0f)
                {
                    Console.Error.WriteLine(
                        $"[cavern-sidecar] self-test FAILED (virtualizer={virtualizer}): abnormal peak={peak}");
                    return 1;
                }
            }

            if (!VerifyMatroskaTrueHdDemuxSelfTest())
            {
                Console.Error.WriteLine("[cavern-sidecar] self-test FAILED: pure-C# Matroska TrueHD extraction check failed.");
                return 1;
            }
            if (!VerifyTrueHdDiskCacheSelfTest())
            {
                Console.Error.WriteLine("[cavern-sidecar] self-test FAILED: TrueHD DAMF disk cache key/atomic/LRU check failed.");
                return 1;
            }

            // Verify bundled truehdd candidate ordering across macOS, Windows, and Linux
            var macArm = DecoderSession.GetTruehddCandidateNames(isWindows: false, isMacOs: true, Architecture.Arm64);
            var winX64 = DecoderSession.GetTruehddCandidateNames(isWindows: true, isMacOs: false, Architecture.X64);
            var linX64 = DecoderSession.GetTruehddCandidateNames(isWindows: false, isMacOs: false, Architecture.X64);
            if (macArm[0] != "truehdd-aarch64-apple-darwin"
                || winX64[0] != "truehdd-x86_64-pc-windows-msvc.exe"
                || linX64[0] != "truehdd-x86_64-unknown-linux-gnu")
            {
                Console.Error.WriteLine("[cavern-sidecar] self-test FAILED: unexpected truehdd platform candidate order.");
                return 1;
            }

            // Verify soft peak limiter: strictly linear <= 0.90, smooth compression > 0.90 to ceiling 0.985
            float lin = DecoderSession.SoftLimitSample(0.75f);
            float kneeEdge = DecoderSession.SoftLimitSample(-0.90f);
            float soft1 = DecoderSession.SoftLimitSample(1.25f);
            float soft2 = DecoderSession.SoftLimitSample(3.0f);
            float nanOut = DecoderSession.SoftLimitSample(float.NaN);
            if (lin != 0.75f || kneeEdge != -0.90f || nanOut != 0.0f
                || !(soft1 > 0.90f && soft1 < soft2 && soft2 <= 0.985f))
            {
                Console.Error.WriteLine(
                    $"[cavern-sidecar] self-test FAILED: soft limiter check failed (lin={lin}, soft1={soft1}, soft2={soft2})");
                return 1;
            }

            // Verify discrete 12-channel 7.1.4 Atmos spatial render output
            Listener.HeadphoneVirtualizer = false;
            Listener.ReplaceChannels(12);
            var listener714 = new Listener(false)
            {
                SampleRate = sr,
                UpdateRate = updateRate,
                MaximumSources = 128,
                Range = 1000f,
                Normalizer = 0f,
            };
            var overheadSrc = new Source
            {
                Clip = clip,
                Position = new System.Numerics.Vector3(-0.5f, 0.8f, 0.5f),
                Volume = 1.0f,
            };
            listener714.AttachSource(overheadSrc);
            float[] rendered714 = listener714.Render();
            listener714.DetachAllSources();
            if (rendered714 is null || rendered714.Length != updateRate * 12)
            {
                Console.Error.WriteLine(
                    $"[cavern-sidecar] self-test FAILED (7.1.4): unexpected length {rendered714?.Length ?? 0}");
                return 1;
            }
            float peak714 = 0f;
            foreach (float sample in rendered714)
            {
                if (!float.IsFinite(sample))
                {
                    Console.Error.WriteLine("[cavern-sidecar] self-test FAILED (7.1.4): non-finite sample");
                    return 1;
                }
                peak714 = MathF.Max(peak714, MathF.Abs(sample));
            }
            if (peak714 < 0.01f)
            {
                Console.Error.WriteLine($"[cavern-sidecar] self-test FAILED (7.1.4): silent output peak={peak714}");
                return 1;
            }

            Console.Error.WriteLine(
                $"[cavern-sidecar] self-test OK: Cavern {Listener.Version}, verified stereo/binaural + 12ch 7.1.4 PCM, matched loudness + 0.985 tanh soft limiter, zero-ffmpeg Matroska TrueHD demux, and bundled truehdd resolution.");
            return 0;
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"[cavern-sidecar] self-test FAILED: {ex}");
            return 1;
        }
    }

    private static bool VerifyMatroskaTrueHdDemuxSelfTest()
    {
        static byte[] MakeElem(uint id, byte[] payload)
        {
            using var ms = new MemoryStream();
            if (id > 0xFFFFFF) ms.WriteByte((byte)(id >> 24));
            if (id > 0xFFFF) ms.WriteByte((byte)(id >> 16));
            if (id > 0xFF) ms.WriteByte((byte)(id >> 8));
            ms.WriteByte((byte)id);
            int len = payload.Length;
            if (len < 127)
            {
                ms.WriteByte((byte)(0x80 | len));
            }
            else
            {
                ms.WriteByte((byte)(0x40 | ((len >> 8) & 0x3F)));
                ms.WriteByte((byte)(len & 0xFF));
            }
            ms.Write(payload, 0, payload.Length);
            return ms.ToArray();
        }

        static byte[] Concat(params byte[][] parts)
        {
            int total = 0;
            foreach (var p in parts) total += p.Length;
            byte[] res = new byte[total];
            int off = 0;
            foreach (var p in parts)
            {
                Buffer.BlockCopy(p, 0, res, off, p.Length);
                off += p.Length;
            }
            return res;
        }

        // Track 1: decoy A_FLAC, Track 2: target A_TRUEHD
        byte[] track1 = MakeElem(0xAE, Concat(
            MakeElem(0xD7, new byte[] { 1 }),
            MakeElem(0x86, Encoding.ASCII.GetBytes("A_FLAC"))));
        byte[] track2 = MakeElem(0xAE, Concat(
            MakeElem(0xD7, new byte[] { 2 }),
            MakeElem(0x86, Encoding.ASCII.GetBytes("A_TRUEHD"))));
        byte[] tracks = MakeElem(0x1654AE6B, Concat(track1, track2));

        // 7 synthetic TrueHD frames (first carries major syncword 0xF8 0x72 0x6F 0xBA)
        byte[] f1 = { 0x00, 0x0A, 0x11, 0x22, 0xF8, 0x72, 0x6F, 0xBA, 0x00, 0x01 };
        byte[] f2 = { 0xA1, 0xA2, 0xA3, 0xA4 };
        byte[] f3 = { 0xB1, 0xB2, 0xB3, 0xB4, 0xB5 };
        byte[] f4 = { 0xC1, 0xC2, 0xC3 };
        byte[] f5 = { 0xD1, 0xD2, 0xD3 };
        byte[] f6 = { 0xE1, 0xE2, 0xE3, 0xE4 };
        byte[] f7 = { 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6 };

        // Decoy Track 1 SimpleBlock (must be ignored)
        byte[] decoyBlock = MakeElem(0xA3, Concat(new byte[] { 0x81, 0x00, 0x00, 0x00 }, new byte[] { 0xDE, 0xAD }));
        // Track 2 SimpleBlock (no lacing): f1
        byte[] sbNoLace = MakeElem(0xA3, Concat(new byte[] { 0x82, 0x00, 0x00, 0x00 }, f1));
        // Track 2 SimpleBlock (Xiph lacing, flags=0x02): f2 (4 bytes), f3 (5 bytes)
        byte[] sbXiph = MakeElem(0xA3, Concat(new byte[] { 0x82, 0x00, 0x01, 0x02, 0x01, 0x04 }, f2, f3));
        // Track 2 BlockGroup -> Block (Fixed-size lacing, flags=0x04): f4 (3 bytes), f5 (3 bytes)
        byte[] bgFixed = MakeElem(0xA0, MakeElem(0xA1, Concat(new byte[] { 0x82, 0x00, 0x02, 0x04, 0x01 }, f4, f5)));
        // Track 2 SimpleBlock (EBML lacing, flags=0x06): f6 (4 bytes -> VINT 0x84), f7 (6 bytes)
        byte[] sbEbml = MakeElem(0xA3, Concat(new byte[] { 0x82, 0x00, 0x03, 0x06, 0x01, 0x84 }, f6, f7));

        byte[] cluster = MakeElem(0x1F43B675, Concat(decoyBlock, sbNoLace, sbXiph, bgFixed, sbEbml));
        byte[] ebmlHeader = MakeElem(0x1A45DFA3, MakeElem(0x4282, Encoding.ASCII.GetBytes("matroska")));
        byte[] segment = MakeElem(0x18538067, Concat(tracks, cluster));
        byte[] mkaBytes = Concat(ebmlHeader, segment);

        byte[] expected = Concat(f1, f2, f3, f4, f5, f6, f7);
        using var src = new MemoryStream(mkaBytes);
        using var dst = new MemoryStream();
        if (!MatroskaTrueHdDemuxer.TryExtract(src, dst)) return false;
        return dst.ToArray().AsSpan().SequenceEqual(expected);
    }

    private static bool VerifyTrueHdDiskCacheSelfTest()
    {
        string root = Path.Combine(Path.GetTempPath(), $"void-truehd-cache-test-{Guid.NewGuid():N}");
        try
        {
            Directory.CreateDirectory(root);
            string sampleFile = Path.Combine(root, "track.mka");
            File.WriteAllBytes(sampleFile, new byte[] { 1, 2, 3, 4 });

            string key1 = DecoderSession.ComputeTrueHdCacheKey(sampleFile);
            string key2 = DecoderSession.ComputeTrueHdCacheKey(sampleFile);
            if (string.IsNullOrEmpty(key1) || key1 != key2 || key1.Length != 32) return false;

            // Mutating file size must invalidate the cache key
            File.WriteAllBytes(sampleFile, new byte[] { 1, 2, 3, 4, 5, 6 });
            string key3 = DecoderSession.ComputeTrueHdCacheKey(sampleFile);
            if (key3 == key1) return false;

            // Atomic staging -> rename + cache hit check + LRU eviction respecting protected entry
            string cacheRoot = Path.Combine(root, "cache");
            Directory.CreateDirectory(cacheRoot);

            string oldDir = Path.Combine(cacheRoot, "entry_old");
            Directory.CreateDirectory(oldDir);
            File.WriteAllBytes(Path.Combine(oldDir, "master.atmos"), new byte[1024]);
            string oldMarker = Path.Combine(oldDir, ".last_access");
            File.WriteAllText(oldMarker, "1");
            File.SetLastWriteTimeUtc(oldMarker, DateTime.UtcNow.AddHours(-2));

            string stageDir = Path.Combine(cacheRoot, ".tmp-new-stage");
            string newDir = Path.Combine(cacheRoot, "entry_new");
            Directory.CreateDirectory(stageDir);
            File.WriteAllBytes(Path.Combine(stageDir, "master.atmos"), new byte[1024]);
            Directory.Move(stageDir, newDir);

            if (!DecoderSession.TryFindCachedTrueHdOutput(newDir, out string found) || !found.EndsWith("master.atmos"))
            {
                return false;
            }

            // Cap at 1500 bytes: must evict entry_old and keep protected entry_new
            DecoderSession.EnforceTrueHdCacheCap(cacheRoot, maxBytes: 1500, protectedDir: newDir);
            return !Directory.Exists(oldDir) && Directory.Exists(newDir);
        }
        finally
        {
            try { if (Directory.Exists(root)) Directory.Delete(root, recursive: true); } catch { /* ignore */ }
        }
    }

    private static void WriteMetadata(
        Stream output,
        (int SampleRate, ushort Channels, bool HasObjects, ushort ObjectCount, long TotalSamples) meta)
    {
        Span<byte> buf = stackalloc byte[17];
        BinaryPrimitives.WriteUInt32LittleEndian(buf.Slice(0, 4), (uint)meta.SampleRate);
        BinaryPrimitives.WriteUInt16LittleEndian(buf.Slice(4, 2), meta.Channels);
        buf[6] = meta.HasObjects ? (byte)1 : (byte)0;
        BinaryPrimitives.WriteUInt16LittleEndian(buf.Slice(7, 2), meta.ObjectCount);
        BinaryPrimitives.WriteInt64LittleEndian(buf.Slice(9, 8), meta.TotalSamples);
        WriteFrame(output, ResponseType.Metadata, buf);
    }

    private static void WriteError(Stream output, string message)
    {
        byte[] bytes = Encoding.UTF8.GetBytes(message);
        WriteFrame(output, ResponseType.Error, bytes);
    }

    private static void WriteFrame(Stream output, ResponseType type, ReadOnlySpan<byte> payload)
    {
        Span<byte> header = stackalloc byte[5];
        header[0] = (byte)type;
        BinaryPrimitives.WriteUInt32LittleEndian(header.Slice(1, 4), (uint)payload.Length);
        output.Write(header);
        if (!payload.IsEmpty)
        {
            output.Write(payload);
        }
        output.Flush();
    }

    private static bool ReadExact(Stream stream, byte[] buffer, int count)
    {
        int readTotal = 0;
        while (readTotal < count)
        {
            int n = stream.Read(buffer, readTotal, count - readTotal);
            if (n <= 0)
            {
                return false;
            }
            readTotal += n;
        }
        return true;
    }
}
