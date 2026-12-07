# SPDX-License-Identifier: AGPL-3.0-or-later
#
# Undying-Patch.ps1 - make the patched copy of the New World client (UndyingNewWorld.exe).
#
# Ported from BlightedEmu scripts/patch-client.py (AGPL-3.0-or-later). This is a port of
#   patch-client.py <Bin64> --aws-proxy --skip-lua            (default mode)
#   patch-client.py <Bin64> --verify --aws-proxy --skip-lua   (-Verify)
# The Lua pak patch and --revert are not ported.
#
# NewWorld.exe is only read, never changed. The script writes NewWorld.exe.orig (a backup, only
# when there is none yet) and UndyingNewWorld.exe next to it.
#
# Needs only Windows PowerShell 5.1. Run it like this:
#   powershell -NoProfile -ExecutionPolicy Bypass -File Undying-Patch.ps1
#   powershell -NoProfile -ExecutionPolicy Bypass -File Undying-Patch.ps1 -Bin64 "D:\Games\New World\Bin64"
#   powershell -NoProfile -ExecutionPolicy Bypass -File Undying-Patch.ps1 -Verify

[CmdletBinding()]
param(
    [string]$Bin64,
    [switch]$Verify
)

$ErrorActionPreference = 'Stop'

$OfficialName = 'NewWorld.exe'
$BackupName = 'NewWorld.exe.orig'
$PatchedName = 'UndyingNewWorld.exe'

$source = @'
// SPDX-License-Identifier: AGPL-3.0-or-later
// Ported from BlightedEmu scripts/patch-client.py. C# 5 only (Windows PowerShell 5.1 Add-Type).
using System;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

namespace Undying
{
    public class PatchException : Exception
    {
        public PatchException(string message) : base(message) { }
    }

    public sealed class Edit
    {
        public string Name;
        public int Site;
        public byte[] New;
    }

    // A fixed-length byte pattern: literal bytes, "any byte" positions (Python's "." with
    // re.DOTALL), and at most one back-reference (Python's (?P=name)).
    public sealed class Pat
    {
        private readonly List<byte> bytes = new List<byte>();
        private readonly List<bool> wild = new List<bool>();
        public int RefSrc = -1;
        public int RefDst = -1;
        public int RefLen = 0;

        public int Length { get { return bytes.Count; } }

        public Pat Lit(byte[] literal)
        {
            foreach (byte b in literal) { bytes.Add(b); wild.Add(false); }
            return this;
        }

        public Pat Hex(string hex) { return Lit(Patcher.FromHex(hex)); }

        public Pat Any(int count)
        {
            for (int i = 0; i < count; i++) { bytes.Add(0); wild.Add(true); }
            return this;
        }

        public Pat BackRef(int source, int length)
        {
            RefSrc = source; RefDst = bytes.Count; RefLen = length;
            return Any(length);
        }

        public byte[] Bytes() { return bytes.ToArray(); }
        public bool[] Wild() { return wild.ToArray(); }
    }

    internal struct Section
    {
        public long Address;      // image base + RVA
        public long RawStart;
        public long RawSize;
        public long VirtualSize;
        public uint Characteristics;
    }

    public sealed class Patcher
    {
        // ---- constants (same names and values as patch-client.py) ----
        const string SIGNATURE = "899158010000" + "4c898188010000" + "c3";
        const int VERIFY_MODE_WRITE_LEN = 6;
        const string SONIC_END_SESSION =
            "48895c2408" + "4889742418" + "4889542410" + "57" + "4883ec20" + "488bfa" + "488bd9" +
            "488b02" + "4c8b4008" + "488d4a08" + "41ffd0" + "c6435801" + "488b07" + "4885c0" + "741f" +
            "488b00" + "4885c0" + "7410" + "41b802000000" + "488d5708" + "488d4f08" + "ffd0" +
            "48c70700000000" + "488b5c2430" + "488b742440" + "4883c420" + "5f" + "c3";
        const uint TICKET_HANDLE_FIELD = 0x2F0;
        const uint TICKET_LENGTH_FIELD = 0x388;
        const uint NO_TICKET_HANDLE = 0;
        const uint STEAM_RESULT_OK = 1;
        const uint EMPTY_TICKET_LENGTH = 0;
        const string GET_TICKET_EPILOGUE = "4883c420" + "5b" + "c3";
        const int TICKET_RESPONSE_STACK = 0x30;
        const string CHAT_RESTRICTION_VARIABLE = "javelin.social.enable-vpc-restrictions";
        const string AGID_ENABLE_VARIABLE = "javelin.enable-agid-account-linking";
        const string AGID_COOLDOWN_SECS_VARIABLE = "javelin.agid-link-modal-cooldown-secs";
        const string AGID_BUTTON_COOLDOWN_VARIABLE = "javelin.agid-link-modal-button-cooldown";
        const int LEA_RIP_LEN = 7;
        const string AWS_PROXY_HOST = "127.0.0.1";
        const uint AWS_PROXY_PORT = 47443;
        const uint CONFIG_PROXY_HOST = 0xA0;
        const uint CONFIG_PROXY_HOST_SIZE = 0xB0;
        const int INLINE_STRING_CAPACITY = 15;
        const uint CONFIG_PROXY_PORT = 0xC0;
        const uint CONFIG_VERIFY_SSL = 0x1B8;
        const int CALL_LEN = 5;
        const int JUMP_LEN = 5;
        const string S3_VERIFY_SSL_WRITE = "c684240802000001" + "c744247001000000";
        const int S3_VERIFY_SSL_IMMEDIATE = 7;
        const byte INT3 = 0xCC;
        const int CAVE_RUN_MIN = 256;
        const int CAVE_SLOT = 0x50;
        const int CAVE_ALIGN = 16;
        const int DWORD_LEN = 4;
        const int PE_OFFSET_FIELD = 0x3C;
        const int FILE_HEADER_LEN = 24;
        const int SECTION_COUNT_FIELD = 6;
        const int OPTIONAL_HEADER_SIZE_FIELD = 20;
        const int IMAGE_BASE_FIELD = 24;
        const int SECTION_HEADER_LEN = 40;
        const int SECTION_FIELDS_OFFSET = 8;
        const int SECTION_CHARACTERISTICS_OFFSET = 36;
        const uint IMAGE_SCN_MEM_EXECUTE = 0x20000000;

        // name, bytes before the constructor call, replayed instruction(s), bytes after.
        static readonly string[][] AWS_CONFIG_SITES = new string[][] {
            new string[] { "remote-config proxy", "488d4c2450", "4488bc24ac000000", "488b15" },
            new string[] { "analytics proxy", "488d4df0", "c6454c00", "c7451001000000" },
            new string[] { "analytics credentials proxy", "488d4d10", "c6456c00", "488d442430" },
            new string[] { "news proxy", "488d4df0", "c6454c00", "488d55f0" },
            new string[] { "region ping proxy", "488d4c2430", "8bc53886e8010000", "0f95c0" },
        };

        readonly byte[] data;
        List<Section> sectionTable;

        Patcher(byte[] data) { this.data = data; }

        // ---- helpers ----
        static void Fail(string message) { throw new PatchException(message); }

        public static byte[] FromHex(string hex)
        {
            byte[] result = new byte[hex.Length / 2];
            for (int i = 0; i < result.Length; i++)
                result[i] = Convert.ToByte(hex.Substring(i * 2, 2), 16);
            return result;
        }

        static byte[] U32(uint value) { return BitConverter.GetBytes(value); }

        static void Add(List<byte> code, byte[] more) { code.AddRange(more); }

        // Python: struct.pack("<i", target - (source + length))
        static byte[] Rel32(long source, int length, long target)
        {
            long delta = target - (source + length);
            if (delta < int.MinValue || delta > int.MaxValue)
                Fail("a relative jump or call does not fit 32 bits");
            return BitConverter.GetBytes((int)delta);
        }

        // Python: list(pattern.finditer(data)) - leftmost, non-overlapping matches.
        static List<int> FindAll(byte[] d, Pat pattern)
        {
            byte[] pb = pattern.Bytes();
            bool[] pw = pattern.Wild();
            int n = pb.Length;
            List<int> found = new List<int>();
            if (n == 0) return found;
            bool first = !pw[0];
            byte b0 = pb[0];
            int refSrc = pattern.RefSrc, refDst = pattern.RefDst, refLen = pattern.RefLen;
            int last = d.Length - n;
            int i = 0;
            while (i <= last)
            {
                if (first && d[i] != b0) { i++; continue; }
                int j = 1;
                for (; j < n; j++)
                {
                    if (!pw[j] && d[i + j] != pb[j]) break;
                }
                if (j == n && refSrc >= 0)
                {
                    for (int k = 0; k < refLen; k++)
                    {
                        if (d[i + refSrc + k] != d[i + refDst + k]) { j = 0; break; }
                    }
                }
                if (j == n) { found.Add(i); i += n; }
                else i++;
            }
            return found;
        }

        int FindUnique(Pat pattern, string what)
        {
            List<int> matches = FindAll(data, pattern);
            if (matches.Count == 0)
                Fail(what + " signature not found; the client build may have changed");
            if (matches.Count > 1)
                Fail(what + " signature found more than once; aborting");
            return matches[0];
        }

        List<Section> Sections()
        {
            if (sectionTable != null) return sectionTable;
            List<Section> table = new List<Section>();
            try
            {
                long pe = BitConverter.ToUInt32(data, PE_OFFSET_FIELD);
                int count = BitConverter.ToUInt16(data, checked((int)(pe + SECTION_COUNT_FIELD)));
                int optionalSize = BitConverter.ToUInt16(data, checked((int)(pe + OPTIONAL_HEADER_SIZE_FIELD)));
                ulong imageBase = BitConverter.ToUInt64(data, checked((int)(pe + FILE_HEADER_LEN + IMAGE_BASE_FIELD)));
                long header = pe + FILE_HEADER_LEN + optionalSize;
                for (int index = 0; index < count; index++)
                {
                    int entry = checked((int)(header + (long)index * SECTION_HEADER_LEN));
                    Section s = new Section();
                    s.VirtualSize = BitConverter.ToUInt32(data, entry + SECTION_FIELDS_OFFSET);
                    uint rva = BitConverter.ToUInt32(data, entry + SECTION_FIELDS_OFFSET + 4);
                    s.RawSize = BitConverter.ToUInt32(data, entry + SECTION_FIELDS_OFFSET + 8);
                    s.RawStart = BitConverter.ToUInt32(data, entry + SECTION_FIELDS_OFFSET + 12);
                    s.Characteristics = BitConverter.ToUInt32(data, entry + SECTION_CHARACTERISTICS_OFFSET);
                    s.Address = checked((long)(imageBase + rva));
                    table.Add(s);
                }
            }
            catch (Exception)
            {
                Fail("not a readable PE file");
            }
            sectionTable = table;
            return table;
        }

        long VirtualAddress(long fileOffset)
        {
            foreach (Section s in Sections())
            {
                if (s.RawStart <= fileOffset && fileOffset < s.RawStart + s.RawSize)
                    return s.Address + fileOffset - s.RawStart;
            }
            Fail(string.Format("file offset 0x{0:X} is in no section", fileOffset));
            return 0;
        }

        long CallTarget(int call)
        {
            return VirtualAddress(call) + CALL_LEN + BitConverter.ToInt32(data, call + 1);
        }

        static long PyMod(long value, long modulus)
        {
            long r = value % modulus;
            if (r < 0) r += modulus;
            return r;
        }

        // First aligned byte of the first INT3 run of CAVE_RUN_MIN bytes, in the loaded part of a
        // code section, that still has room for every cave slot.
        int CaveStart()
        {
            foreach (Section s in Sections())
            {
                if ((s.Characteristics & IMAGE_SCN_MEM_EXECUTE) == 0) continue;
                long end = s.RawStart + Math.Min(s.RawSize, s.VirtualSize);
                if (end > data.Length) end = data.Length;
                long i = s.RawStart;
                while (i < end)
                {
                    if (data[i] != INT3) { i++; continue; }
                    long runStart = i;
                    while (i < end && data[i] == INT3) i++;
                    long runEnd = i;
                    if (runEnd - runStart < CAVE_RUN_MIN) continue;
                    long start = runStart + PyMod(-(s.Address + runStart - s.RawStart), CAVE_ALIGN);
                    if (runEnd - start >= (long)CAVE_SLOT * AWS_CONFIG_SITES.Length)
                        return (int)start;
                }
            }
            Fail("no INT3 padding for the AWS proxy code caves");
            return 0;
        }

        static byte[] ConfigCave(long cave, byte[] replayed, long resume)
        {
            List<byte> hostBytes = new List<byte>(Encoding.ASCII.GetBytes(AWS_PROXY_HOST));
            hostBytes.Add(0);
            while (hostBytes.Count % DWORD_LEN != 0) hostBytes.Add(0);
            byte[] host = hostBytes.ToArray();
            List<byte> code = new List<byte>();
            for (int index = 0; index < host.Length; index += DWORD_LEN)
            {
                Add(code, FromHex("c780"));
                Add(code, U32(CONFIG_PROXY_HOST + (uint)index));
                for (int k = 0; k < DWORD_LEN; k++) code.Add(host[index + k]);
            }
            Add(code, FromHex("48c780"));
            Add(code, U32(CONFIG_PROXY_HOST_SIZE));
            Add(code, U32((uint)AWS_PROXY_HOST.Length));
            Add(code, FromHex("c780"));
            Add(code, U32(CONFIG_PROXY_PORT));
            Add(code, U32(AWS_PROXY_PORT));
            Add(code, FromHex("c680"));
            Add(code, U32(CONFIG_VERIFY_SSL));
            code.Add(0);
            Add(code, replayed);
            byte[] jump = Rel32(cave + code.Count, JUMP_LEN, resume);
            code.Add(0xE9);
            Add(code, jump);
            if (code.Count > CAVE_SLOT)
                Fail("an AWS proxy code cave is larger than its slot");
            return code.ToArray();
        }

        static Edit MakeEdit(string name, int site, byte[] bytes)
        {
            Edit e = new Edit();
            e.Name = name; e.Site = site; e.New = bytes;
            return e;
        }

        List<Edit> PlanAwsProxy()
        {
            if (AWS_PROXY_HOST.Length > INLINE_STRING_CAPACITY)
                Fail("the AWS proxy host does not fit the inline string buffer");
            Pat constructorPattern = new Pat()
                .Hex("48894c2408" + "53" + "56" + "57" + "4883ec30" + "488bf9" + "33f6")
                .Hex("e8").Any(4)
                .Hex("90" + "c7472001000000");
            long constructor = VirtualAddress(FindUnique(constructorPattern, "ClientConfiguration"));
            List<Edit> edits = new List<Edit>();
            int cave = CaveStart();
            foreach (string[] entry in AWS_CONFIG_SITES)
            {
                string name = entry[0];
                byte[] lead = FromHex(entry[1]);
                byte[] replayed = FromHex(entry[2]);
                Pat pattern = new Pat().Lit(lead).Hex("e8").Any(4).Hex("90").Lit(replayed).Hex(entry[3]);
                List<int> calls = new List<int>();
                foreach (int start in FindAll(data, pattern))
                {
                    if (CallTarget(start + lead.Length) == constructor) calls.Add(start + lead.Length);
                }
                if (calls.Count != 1)
                    Fail(string.Format("{0} signature found {1} times; the client build may have changed", name, calls.Count));
                int site = calls[0] + CALL_LEN;
                int replaced = 1 + replayed.Length;
                long siteVa = VirtualAddress(site);
                long caveVa = VirtualAddress(cave);
                List<byte> jump = new List<byte>();
                jump.Add(0xE9);
                Add(jump, Rel32(siteVa, JUMP_LEN, caveVa));
                for (int k = 0; k < replaced - JUMP_LEN; k++) jump.Add(0x90);
                edits.Add(MakeEdit(name, site, jump.ToArray()));
                edits.Add(MakeEdit(name + " cave", cave, ConfigCave(caveVa, replayed, siteVa + replaced)));
                cave += CAVE_SLOT;
            }
            int verifySsl = FindUnique(new Pat().Hex(S3_VERIFY_SSL_WRITE), "remote-config verifySSL");
            edits.Add(MakeEdit("remote-config verifySSL", verifySsl + S3_VERIFY_SSL_IMMEDIATE, new byte[] { 0 }));
            return edits;
        }

        List<Edit> PlanOfflineTicket()
        {
            Pat getTicket = new Pat()
                .Hex("4053" + "4883ec20" + "488bd9" + "c681e802000001" + "488d0d").Any(4)
                .Hex("488d15").Any(4)
                .Hex("e8").Any(4);
            int requestStart = getTicket.Length;
            getTicket
                .Hex("83bb").Lit(U32(TICKET_HANDLE_FIELD)).Hex("00" + "743d" + "488d0d").Any(4)
                .Hex("ff15").Any(4)
                .Hex("8b93").Lit(U32(TICKET_HANDLE_FIELD))
                .Hex("488b08" + "488b01" + "ff9088000000" + "488d8b8c030000" + "33d2" + "41b8000a0000" + "e8").Any(4)
                .Hex("c783").Lit(U32(TICKET_LENGTH_FIELD)).Lit(U32(EMPTY_TICKET_LENGTH)).Hex("488d0d").Any(4)
                .Hex("ff15").Any(4)
                .Hex("33d2" + "488b08" + "488b01" + "ff5070" + "8983").Lit(U32(TICKET_HANDLE_FIELD))
                .Hex(GET_TICKET_EPILOGUE);
            int requestEnd = getTicket.Length;
            int request = FindUnique(getTicket, "Steam GetTicket");

            Pat onTicket = new Pat()
                .Hex("48895c2410" + "4889742418" + "48897c2420" + "55" + "4154" + "4155" + "4156" + "4157" +
                     "488dac2450faffff" + "4881ecb0060000" + "488bf2" + "488bd9" + "4533ff" + "4489bde0050000" +
                     "448b32" + "8b7a04" + "4488bde0050000" + "488d05").Any(4)
                .Hex("4889442440" + "44897c2448" + "0f28442440" + "660f7f442450" + "4c8d05").Any(4)
                .Hex("488d542450" + "488d8de0050000" + "e8").Any(4)
                .Hex("b802000000" + "4438bde0050000" + "0f45f8" + "488d0d").Any(4)
                .Hex("443bb3").Lit(U32(TICKET_HANDLE_FIELD)).Hex("7411");
            long handler = VirtualAddress(FindUnique(onTicket, "Steam OnAuthSessionTicket"));

            int site = request + requestStart;
            int length = requestEnd - requestStart;
            List<byte> code = new List<byte>();
            Add(code, FromHex("c783"));
            Add(code, U32(TICKET_HANDLE_FIELD));
            Add(code, U32(NO_TICKET_HANDLE));
            uint[] response = new uint[] { NO_TICKET_HANDLE, STEAM_RESULT_OK, EMPTY_TICKET_LENGTH };
            for (int index = 0; index < response.Length; index++)
            {
                Add(code, FromHex("c74424"));
                code.Add((byte)(TICKET_RESPONSE_STACK + index * DWORD_LEN));
                Add(code, U32(response[index]));
            }
            Add(code, FromHex("488d5424"));
            code.Add((byte)TICKET_RESPONSE_STACK);
            Add(code, FromHex("488bcb"));
            long call = VirtualAddress(site) + code.Count;
            byte[] rel = Rel32(call, CALL_LEN, handler);
            code.Add(0xE8);
            Add(code, rel);
            Add(code, FromHex(GET_TICKET_EPILOGUE));
            if (code.Count > length)
                Fail("the offline Steam ticket code is larger than the request it replaces");
            while (code.Count < length) code.Add(INT3);
            List<Edit> edits = new List<Edit>();
            edits.Add(MakeEdit("offline Steam ticket", site, code.ToArray()));
            return edits;
        }

        // LEA RDX,[name] / LEA RCX,[RBP+var] / CALL / MOV R8B,1 (or MOV R8D,imm32) / LEA RDX,[RBP+var]
        int DefaultSite(string variable, bool int32, string what)
        {
            Pat namePattern = new Pat().Lit(new byte[] { 0 }).Lit(Encoding.ASCII.GetBytes(variable)).Lit(new byte[] { 0 });
            long name = VirtualAddress(FindUnique(namePattern, what + " name") + 1);

            Pat creation = new Pat().Hex("488d15");
            int nameGroup = creation.Length;
            creation.Any(4).Hex("488d8d");
            int variableGroup = creation.Length;
            creation.Any(4).Hex("e8").Any(4);
            int defaultGroup;
            if (int32)
            {
                creation.Hex("41b8");
                defaultGroup = creation.Length;
                creation.Any(4);
            }
            else
            {
                creation.Hex("41b0");
                defaultGroup = creation.Length;
                creation.Hex("01");
            }
            creation.Hex("488d95").BackRef(variableGroup, 4);

            List<int> sites = new List<int>();
            foreach (int start in FindAll(data, creation))
            {
                if (VirtualAddress(start) + LEA_RIP_LEN + BitConverter.ToInt32(data, start + nameGroup) == name)
                    sites.Add(start + defaultGroup);
            }
            if (sites.Count != 1)
                Fail(string.Format("{0} site found {1} times; the client build may have changed", what, sites.Count));
            return sites[0];
        }

        List<Edit> PlanPatches(bool awsProxy)
        {
            int verifySite = FindUnique(new Pat().Hex(SIGNATURE), "certificate-verify");
            long sonic = VirtualAddress(FindUnique(new Pat().Hex(SONIC_END_SESSION), "Sonic EndSession"));
            Pat steamPattern = new Pat()
                .Hex("48895c2408" + "4889542410" + "57" + "4883ec20" + "488bfa" + "488bd9" + "4883c130")
                .Hex("e8").Any(4)
                .Hex("488b8b28020000" + "4885c9" + "7407" + "488b01" + "ff5030");
            long steam = VirtualAddress(FindUnique(steamPattern, "Steam EndSession"));
            int slot = FindUnique(new Pat().Lit(BitConverter.GetBytes((ulong)steam)), "Steam EndSession vtable slot");

            List<Edit> edits = new List<Edit>();
            byte[] nops = new byte[VERIFY_MODE_WRITE_LEN];
            for (int i = 0; i < nops.Length; i++) nops[i] = 0x90;
            edits.Add(MakeEdit("certificate bypass", verifySite, nops));
            edits.Add(MakeEdit("exit to desktop", slot, BitConverter.GetBytes((ulong)sonic)));
            edits.AddRange(PlanOfflineTicket());

            edits.Add(MakeEdit("typed chat", DefaultSite(CHAT_RESTRICTION_VARIABLE, false, "chat restriction"), new byte[] { 0 }));

            Pat shadow = new Pat()
                .Hex("4053" + "4883ec20" + "488bd9" + "e8").Any(4)
                .Hex("85c0" + "7510" + "3983").Any(4)
                .Hex("7508" + "b0");
            int yes = shadow.Length;
            shadow.Hex("01").Hex("4883c420" + "5b" + "c3" + "32c0" + "4883c420" + "5b" + "c3");
            edits.Add(MakeEdit("account link", FindUnique(shadow, "shadow account check") + yes, new byte[] { 0 }));

            int enable = DefaultSite(AGID_ENABLE_VARIABLE, false, "AGID link enable");
            int cooldown = DefaultSite(AGID_COOLDOWN_SECS_VARIABLE, true, "AGID link cooldown secs");
            int button = DefaultSite(AGID_BUTTON_COOLDOWN_VARIABLE, true, "AGID link button cooldown");
            edits.Add(MakeEdit("account link enable", enable, new byte[] { 0 }));
            edits.Add(MakeEdit("account link cooldown secs", cooldown, U32(0x7FFFFFFF)));
            edits.Add(MakeEdit("account link button cooldown", button, U32(0x7FFFFFFF)));

            if (awsProxy) edits.AddRange(PlanAwsProxy());
            return edits;
        }

        // ---- public entry points ----
        public static List<Edit> Plan(byte[] original, bool awsProxy)
        {
            return new Patcher(original).PlanPatches(awsProxy);
        }

        // Whether `candidate` has the length of the original and every planned edit.
        public static bool IsPatched(int originalLength, byte[] candidate, List<Edit> edits)
        {
            if (candidate.Length != originalLength) return false;
            foreach (Edit e in edits)
            {
                if (e.Site < 0 || e.Site + e.New.Length > candidate.Length) return false;
                for (int k = 0; k < e.New.Length; k++)
                {
                    if (candidate[e.Site + k] != e.New[k]) return false;
                }
            }
            return true;
        }

        public static byte[] Apply(byte[] original, List<Edit> edits)
        {
            byte[] buffer = (byte[])original.Clone();
            foreach (Edit e in edits)
            {
                if (e.Site < 0 || e.Site + e.New.Length > buffer.Length)
                    Fail(e.Name + ": edit is outside the file");
                Buffer.BlockCopy(e.New, 0, buffer, e.Site, e.New.Length);
            }
            return buffer;
        }

        [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        static extern bool MoveFileExW(string existing, string replacement, uint flags);

        // Write to <patched>.tmp, flush to disk, copy the read-only bit of the official exe, then
        // replace <patched> in one step (Python: fsync + shutil.copymode + os.replace).
        public static void WriteReplace(string official, string patched, byte[] buffer)
        {
            string temporary = patched + ".tmp";
            using (FileStream stream = new FileStream(temporary, FileMode.Create, FileAccess.Write, FileShare.None))
            {
                stream.Write(buffer, 0, buffer.Length);
                stream.Flush(true);
            }
            FileAttributes officialAttributes = File.GetAttributes(official);
            FileAttributes temporaryAttributes = File.GetAttributes(temporary);
            if ((officialAttributes & FileAttributes.ReadOnly) != 0)
                File.SetAttributes(temporary, temporaryAttributes | FileAttributes.ReadOnly);
            else
                File.SetAttributes(temporary, temporaryAttributes & ~FileAttributes.ReadOnly);
            const uint MOVEFILE_REPLACE_EXISTING = 1;
            if (!MoveFileExW(temporary, patched, MOVEFILE_REPLACE_EXISTING))
                throw new IOException(string.Format("could not replace {0} (Windows error {1})", patched, Marshal.GetLastWin32Error()));
        }
    }
}
'@

function Stop-WithError([string]$Message) {
    Write-Host ("error: " + $Message) -ForegroundColor Red
    exit 1
}

# The message of a PatchException thrown inside a .NET call, or $null for any other error.
function Get-PatchMessage($ErrorRecord) {
    $e = $ErrorRecord.Exception
    while ($null -ne $e) {
        if ($e.GetType().FullName -eq 'Undying.PatchException') { return $e.Message }
        $e = $e.InnerException
    }
    return $null
}

function Find-Bin64 {
    $roots = @()
    $keys = @(
        @('HKCU:\Software\Valve\Steam', 'SteamPath'),
        @('HKLM:\SOFTWARE\WOW6432Node\Valve\Steam', 'InstallPath'),
        @('HKLM:\SOFTWARE\Valve\Steam', 'InstallPath')
    )
    foreach ($key in $keys) {
        try {
            $value = (Get-ItemProperty -LiteralPath $key[0] -Name $key[1] -ErrorAction Stop).($key[1])
            if ($value) { $roots += ($value -replace '/', '\') }
        } catch { }
    }
    $libraries = @()
    foreach ($root in $roots) {
        $libraries += $root
        $vdf = Join-Path $root 'steamapps\libraryfolders.vdf'
        if (Test-Path -LiteralPath $vdf) {
            $text = [System.IO.File]::ReadAllText($vdf)
            foreach ($m in [regex]::Matches($text, '"path"\s+"([^"]+)"')) {
                $libraries += ($m.Groups[1].Value -replace '\\\\', '\')
            }
        }
    }
    foreach ($library in $libraries) {
        $candidate = Join-Path $library 'steamapps\common\New World\Bin64'
        if (Test-Path -LiteralPath (Join-Path $candidate $OfficialName) -PathType Leaf) {
            return $candidate
        }
    }
    return $null
}

$timer = [System.Diagnostics.Stopwatch]::StartNew()

if (-not $Bin64) {
    $Bin64 = Find-Bin64
    if (-not $Bin64) {
        Stop-WithError 'could not find "New World\Bin64" in your Steam libraries; pass the folder with -Bin64 "<path to New World\Bin64>"'
    }
    Write-Host ("found the game folder: " + $Bin64)
}
if (Test-Path -LiteralPath $Bin64 -PathType Container) {
    # .NET file calls do not follow PowerShell's current folder, so make the path absolute.
    $Bin64 = (Resolve-Path -LiteralPath $Bin64).ProviderPath
}
$official = Join-Path $Bin64 $OfficialName
$backup = Join-Path $Bin64 $BackupName
$patched = Join-Path $Bin64 $PatchedName

if (-not (Test-Path -LiteralPath $official -PathType Leaf)) {
    Stop-WithError ("not found: " + $official)
}

if (-not ('Undying.Patcher' -as [type])) {
    Add-Type -TypeDefinition $source -Language CSharp
}

try {
    if ($Verify) {
        if (-not (Test-Path -LiteralPath $patched -PathType Leaf)) {
            Write-Host ("missing: " + $patched)
            exit 1
        }
        Write-Host ("reading " + $official + " (not changed)")
        $original = [System.IO.File]::ReadAllBytes($official)
        $edits = [Undying.Patcher]::Plan($original, $true)
        $originalLength = $original.Length
        $original = $null
        Write-Host ("checking " + $patched)
        $candidate = [System.IO.File]::ReadAllBytes($patched)
        $good = [Undying.Patcher]::IsPatched($originalLength, $candidate, $edits)
        if ($good) {
            Write-Host 'patched copy: OK'
            exit 0
        }
        Write-Host 'patched copy: WRONG'
        exit 1
    }

    Write-Host ("reading " + $official + " (not changed)")
    $original = [System.IO.File]::ReadAllBytes($official)
    Write-Host ("searching " + $original.Length + " bytes for the patch sites...")
    $edits = [Undying.Patcher]::Plan($original, $true)
    foreach ($edit in $edits) {
        Write-Host ("{0}: patch site at file offset 0x{1:X}" -f $edit.Name, $edit.Site)
    }

    if (-not (Test-Path -LiteralPath $backup)) {
        [System.IO.File]::Copy($official, $backup)
        Write-Host ("backup written: " + $backup)
    } else {
        Write-Host ("backup kept: " + $backup)
    }

    $originalLength = $original.Length
    $buffer = [Undying.Patcher]::Apply($original, $edits)
    $original = $null
    [Undying.Patcher]::WriteReplace($official, $patched, $buffer)
    $buffer = $null

    $written = [System.IO.File]::ReadAllBytes($patched)
    if (-not [Undying.Patcher]::IsPatched($originalLength, $written, $edits)) {
        Write-Host 'error: verification of the patched copy failed' -ForegroundColor Red
        exit 1
    }
    $names = @()
    foreach ($edit in $edits) { $names += $edit.Name }
    Write-Host ("wrote {0} ({1})" -f $patched, ($names -join ', '))
    Write-Host ("done in {0:N1} seconds" -f $timer.Elapsed.TotalSeconds)
    Write-Host 'patched copy: OK'
    exit 0
} catch {
    $message = Get-PatchMessage $_
    if ($null -ne $message) {
        Stop-WithError ($message + ' (this game build may not be the one this patch supports)')
    }
    Stop-WithError $_.Exception.Message
}
