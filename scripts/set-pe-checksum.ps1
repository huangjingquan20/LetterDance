# NSIS build hook for the completed installer and uninstaller.
param([Parameter(Mandatory)][string]$Path)
$ErrorActionPreference = 'Stop'
$file = (Resolve-Path -LiteralPath $Path).ProviderPath
Add-Type @'
using System.Runtime.InteropServices;
public static class PeChecksum {
    [DllImport("imagehlp.dll", CharSet=CharSet.Unicode, ExactSpelling=true)]
    public static extern uint MapFileAndCheckSumW(string path, out uint stored, out uint computed);
}
'@
function Read-PeChecksum {
    [uint32]$stored = 0
    [uint32]$computed = 0
    $status = [PeChecksum]::MapFileAndCheckSumW($file, [ref]$stored, [ref]$computed)
    if ($status -ne 0 -or $computed -eq 0) { throw "PE checksum failed ($status): $file" }
    return $stored, $computed
}
$stored, $computed = Read-PeChecksum
if ($stored -ne $computed) {
    $stream = [IO.File]::Open($file, 'Open', 'ReadWrite', 'None')
    try {
        $reader = [IO.BinaryReader]::new($stream)
        $stream.Position = 0x3c
        $stream.Position = $reader.ReadUInt32()
        if ($reader.ReadUInt32() -ne 0x4550) { throw 'Invalid PE signature' }
        # Skip the COFF header. CheckSum is at offset 64 in both PE32 and PE32+.
        $stream.Position += 20
        if ($reader.ReadUInt16() -notin 0x10b, 0x20b) { throw 'Invalid PE optional header' }
        $stream.Position += 62
        $stream.Write([BitConverter]::GetBytes([uint32]$computed), 0, 4)
    } finally {
        $stream.Dispose()
    }
    $stored, $computed = Read-PeChecksum
    if ($stored -ne $computed) { throw "PE checksum mismatch: $file" }
}
Write-Output "Verified PE checksum $computed for $file"
