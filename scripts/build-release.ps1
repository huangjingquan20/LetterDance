<#
.SYNOPSIS
    一键构建并验收 LetterDance Windows x64 正式发布包（Setup.exe + 便携版 ZIP + 单文件 EXE）。
.DESCRIPTION
    1. 运行单元测试 (`cargo test --locked`)；
    2. 以 Release + 静态 CRT (`+crt-static`) 编译 `x86_64-pc-windows-msvc` 目标；
    3. 对生成的可执行文件执行严格 PE 门禁：
       - 确认 64 位 PE32+ 且子系统为 Windows GUI（不弹出终端黑框）；
       - 确认导入表仅含 Windows 系统自带 DLL，绝不依赖 VCRUNTIME140 / MSVCP140 / WebView2；
       - 确认已嵌入版本信息、图标与应用清单；
    4. 使用 NSIS 生成免管理员标准安装包 `LetterDance-v<ver>-windows-x64-Setup.exe`；
    5. 生成免安装绿色便携版 `LetterDance-v<ver>-windows-x64.zip`（含 `letter_dance.exe`、`config.toml`、`README.md`、`LICENSE`，无任何终端脚本）；
    6. 输出单文件版 `LetterDance-v<ver>-windows-x64.exe` 并更新 `SHA256SUMS.txt`。
#>
[CmdletBinding()]
param(
    [string]$Version = "",
    [string]$OutDir = "",
    [switch]$SkipTests
)

$ErrorActionPreference = "Stop"

try {
    [Console]::OutputEncoding = [System.Text.Encoding]::UTF8
    $OutputEncoding = [System.Text.Encoding]::UTF8
} catch {}

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path $RepoRoot "dist"
}

# 自动补充 ~/.cargo/bin 到当前构建会话 PATH
$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if ((Test-Path -LiteralPath $cargoBin -PathType Container) -and ($env:PATH -notlike "*$cargoBin*")) {
    $env:PATH = "$cargoBin;$env:PATH"
}

$cargoCmd = Get-Command cargo.exe -ErrorAction SilentlyContinue
if (-not $cargoCmd) {
    throw "未找到 cargo.exe，请先安装 Rust MSVC 工具链（仅开发者编译需要）。"
}

# 读取 Cargo.toml 版本号
if ([string]::IsNullOrWhiteSpace($Version)) {
    $cargoToml = Get-Content -LiteralPath (Join-Path $RepoRoot "Cargo.toml") -Raw -Encoding UTF8
    if ($cargoToml -match '(?m)^\s*version\s*=\s*"([^"]+)"') {
        $Version = $Matches[1]
    } else {
        throw "无法从 Cargo.toml 解析 package.version"
    }
}
$CleanVer = $Version.Trim().TrimStart("v", "V")
$Tag = "v$CleanVer"
$ViVer = if ($CleanVer -match '^(\d+)\.(\d+)\.(\d+)') {
    "$($Matches[1]).$($Matches[2]).$($Matches[3]).0"
} else {
    throw "无效的版本号格式: '$Version'（期望如 0.1.1 或 v0.1.1）"
}

function Inspect-PeBinary {
    param([string]$Path)
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    if ($bytes.Length -lt 256 -or [BitConverter]::ToUInt16($bytes, 0) -ne 0x5A4D) {
        throw "无效 PE 文件: $Path"
    }
    $pe = [BitConverter]::ToInt32($bytes, 0x3C)
    if ([BitConverter]::ToUInt32($bytes, $pe) -ne 0x00004550) {
        throw "缺少 PE00 签名: $Path"
    }
    $numSec = [BitConverter]::ToUInt16($bytes, $pe + 6)
    $optSize = [BitConverter]::ToUInt16($bytes, $pe + 20)
    $opt = $pe + 24
    $magic = [BitConverter]::ToUInt16($bytes, $opt)
    if ($magic -ne 0x020B) {
        throw "目标可执行文件不是 64 位 PE32+ (Magic=0x$($magic.ToString('X')))"
    }
    $subsystem = [BitConverter]::ToUInt16($bytes, $opt + 68)
    $checksum = [BitConverter]::ToUInt32($bytes, $opt + 64)
    $dllFlags = [BitConverter]::ToUInt16($bytes, $opt + 70)
    if ($checksum -eq 0 -or ($dllFlags -band 0x4000) -eq 0) {
        throw "主程序缺少 PE 校验和或 CFG 标志，请检查 MSVC 链接参数"
    }
    $importRva = [BitConverter]::ToUInt32($bytes, $opt + 120)
    $resourceRva = [BitConverter]::ToUInt32($bytes, $opt + 128)
    $delayImportRva = [BitConverter]::ToUInt32($bytes, $opt + 216)
    $secOff = $opt + $optSize
    $sections = for ($i = 0; $i -lt $numSec; $i++) {
        $o = $secOff + $i * 40
        [pscustomobject]@{
            VA      = [BitConverter]::ToUInt32($bytes, $o + 12)
            RawSize = [BitConverter]::ToUInt32($bytes, $o + 16)
            RawPtr  = [BitConverter]::ToUInt32($bytes, $o + 20)
            VSize   = [BitConverter]::ToUInt32($bytes, $o + 8)
        }
    }

    function RvaToOff([uint32]$rva) {
        foreach ($s in $sections) {
            $span = [Math]::Max([uint32]$s.VSize, [uint32]$s.RawSize)
            if ($rva -ge $s.VA -and $rva -lt ($s.VA + $span)) {
                $delta = $rva - $s.VA
                if ($delta -lt $s.RawSize) { return [int]($s.RawPtr + $delta) }
            }
        }
        return -1
    }

    function ReadAscii([int]$off) {
        if ($off -lt 0 -or $off -ge $bytes.Length) { return "" }
        $sb = New-Object System.Text.StringBuilder
        while ($off -lt $bytes.Length -and $bytes[$off] -ne 0) {
            [void]$sb.Append([char]$bytes[$off])
            $off++
        }
        return $sb.ToString().ToLowerInvariant()
    }

    $imports = New-Object System.Collections.Generic.List[string]
    if ($importRva -ne 0) {
        $impOff = RvaToOff $importRva
        while ($impOff -ge 0 -and ($impOff + 20) -le $bytes.Length) {
            $nameRva = [BitConverter]::ToUInt32($bytes, $impOff + 12)
            $ft = [BitConverter]::ToUInt32($bytes, $impOff + 16)
            if ($nameRva -eq 0 -and $ft -eq 0) { break }
            $dll = ReadAscii (RvaToOff $nameRva)
            if ($dll) { $imports.Add($dll) }
            $impOff += 20
        }
    }

    $delayImports = New-Object System.Collections.Generic.List[string]
    if ($delayImportRva -ne 0) {
        $dOff = RvaToOff $delayImportRva
        while ($dOff -ge 0 -and ($dOff + 32) -le $bytes.Length) {
            $nameRva = [BitConverter]::ToUInt32($bytes, $dOff + 4)
            $iatRva = [BitConverter]::ToUInt32($bytes, $dOff + 12)
            if ($nameRva -eq 0 -and $iatRva -eq 0) { break }
            $dll = ReadAscii (RvaToOff $nameRva)
            if ($dll) { $delayImports.Add($dll) }
            $dOff += 32
        }
    }

    $resourceTypes = New-Object System.Collections.Generic.List[int]
    if ($resourceRva -ne 0) {
        $rOff = RvaToOff $resourceRva
        if ($rOff -ge 0 -and ($rOff + 16) -le $bytes.Length) {
            $namedCnt = [BitConverter]::ToUInt16($bytes, $rOff + 12)
            $idCnt = [BitConverter]::ToUInt16($bytes, $rOff + 14)
            $entryStart = $rOff + 16 + ($namedCnt * 8)
            for ($i = 0; $i -lt $idCnt; $i++) {
                $eOff = $entryStart + ($i * 8)
                if (($eOff + 8) -gt $bytes.Length) { break }
                $typeId = [BitConverter]::ToUInt32($bytes, $eOff)
                $resourceTypes.Add([int]($typeId -band 0xFFFF))
            }
        }
    }

    return [pscustomobject]@{
        Subsystem     = $subsystem
        Imports       = $imports.ToArray()
        DelayImports  = $delayImports.ToArray()
        ResourceTypes = $resourceTypes.ToArray()
    }
}

function Find-MakeNsis {
    $cmd = Get-Command makensis.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    foreach ($cand in @(
        "${env:ProgramFiles(x86)}\NSIS\makensis.exe",
        "${env:ProgramFiles}\NSIS\makensis.exe",
        "C:\ProgramData\chocolatey\bin\makensis.exe"
    )) {
        if (Test-Path -LiteralPath $cand -PathType Leaf) { return $cand }
    }
    throw "未找到 NSIS (makensis.exe)。请先安装 NSIS：winget install --id NSIS.NSIS --exact"
}

Push-Location $RepoRoot
try {
    if (-not $SkipTests) {
        Write-Host "[1/6] 运行单元测试 (cargo test --locked)..." -ForegroundColor Cyan
        & cargo test --locked
        if ($LASTEXITCODE -ne 0) { throw "cargo test 失败 (退出码 $LASTEXITCODE)" }
    } else {
        Write-Host "[1/6] 已跳过单元测试 (-SkipTests)" -ForegroundColor Yellow
    }

    Write-Host "[2/6] 编译 Windows x64 Release 静态版 (+crt-static)..." -ForegroundColor Cyan
    # 防止外部环境残留 RUSTFLAGS 静默覆盖 .cargo/config.toml 中的 +crt-static 配置
    $hadRustflags = Test-Path Env:RUSTFLAGS
    $prevRustflags = if ($hadRustflags) { $env:RUSTFLAGS } else { $null }
    try {
        if ($hadRustflags) { Remove-Item Env:RUSTFLAGS }
        & cargo build --release --locked --target x86_64-pc-windows-msvc
        if ($LASTEXITCODE -ne 0) { throw "cargo build 失败 (退出码 $LASTEXITCODE)" }
    } finally {
        if ($hadRustflags) { $env:RUSTFLAGS = $prevRustflags }
    }

    $exeSrc = (Resolve-Path "target\x86_64-pc-windows-msvc\release\letter_dance.exe").Path

    Write-Host "[3/6] 执行 PE 零外部依赖、GUI 子系统与内嵌资源门禁校验..." -ForegroundColor Cyan
    $pe = Inspect-PeBinary -Path $exeSrc
    if ($pe.Subsystem -ne 2) {
        throw "PE 子系统不是 Windows GUI (Subsystem=$($pe.Subsystem))，正式版禁止弹出控制台窗口！"
    }
    $allImports = @($pe.Imports) + @($pe.DelayImports)
    $forbidden = @($allImports | Where-Object {
        $_ -like "vcruntime140*" -or
        $_ -like "msvcp140*" -or
        $_ -like "ucrtbase*" -or
        $_ -like "api-ms-win-crt-*" -or
        $_ -like "webview2*"
    })
    if ($forbidden.Count -gt 0) {
        throw "正式版意外导入了外部运行库 DLL: $($forbidden -join ', ')"
    }
    foreach ($reqRes in @(
        @{ Id = 3;  Name = "RT_ICON" },
        @{ Id = 14; Name = "RT_GROUP_ICON" },
        @{ Id = 16; Name = "RT_VERSION" },
        @{ Id = 24; Name = "RT_MANIFEST" }
    )) {
        if ($pe.ResourceTypes -notcontains $reqRes.Id) {
            throw "正式版缺少必需内嵌资源 $($reqRes.Name) (ID=$($reqRes.Id))"
        }
    }
    $verInfo = (Get-Item -LiteralPath $exeSrc).VersionInfo
    if ($verInfo.ProductName -ne "LetterDance" -or $verInfo.FileVersion -ne $ViVer) {
        throw "内嵌 PE 版本信息与发布版本号不一致 (ProductName='$($verInfo.ProductName)', FileVersion='$($verInfo.FileVersion)', 期望 '$ViVer'；请确认 Cargo.toml version 与 -Version 同步)"
    }
    Write-Host "       Subsystem : Windows GUI (2)" -ForegroundColor Green
    Write-Host "       Version   : $($verInfo.ProductName) $($verInfo.FileVersion)" -ForegroundColor Green
    Write-Host "       Resources : $($pe.ResourceTypes -join ', ') (ICON/GROUP_ICON/VERSION/MANIFEST)" -ForegroundColor Green
    Write-Host "       DLL 导入  : $($pe.Imports -join ', ')" -ForegroundColor Gray
    if ($pe.DelayImports.Count -gt 0) {
        Write-Host "       延迟导入  : $($pe.DelayImports -join ', ')" -ForegroundColor Gray
    }

    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
    $OutDirFull = (Resolve-Path $OutDir).Path

    $setupName = "LetterDance-$Tag-windows-x64-Setup.exe"
    $exeName = "LetterDance-$Tag-windows-x64.exe"
    $zipName = "LetterDance-$Tag-windows-x64.zip"
    $setupOut = Join-Path $OutDirFull $setupName
    $exeOut = Join-Path $OutDirFull $exeName
    $zipOut = Join-Path $OutDirFull $zipName

    Write-Host "[4/6] 编译 NSIS 标准安装包 -> $setupOut" -ForegroundColor Cyan
    $makensis = Find-MakeNsis
    $iconFull = (Resolve-Path "assets\letter_dance.ico").Path
    & $makensis /INPUTCHARSET UTF8 "/DVERSION=$($verInfo.ProductVersion)" "/DVI_VER=$ViVer" "/DEXE_FILE=$exeSrc" "/DICON_FILE=$iconFull" "/DOUT_FILE=$setupOut" "installer\LetterDance.nsi"
    if ($LASTEXITCODE -ne 0) { throw "makensis 编译失败 (退出码 $LASTEXITCODE)" }
    $setupVer = (Get-Item -LiteralPath $setupOut).VersionInfo
    if ($setupVer.ProductName -ne "LetterDance" -or $setupVer.FileVersion -ne $ViVer) {
        throw "安装包版本信息异常 (ProductName='$($setupVer.ProductName)', FileVersion='$($setupVer.FileVersion)', 期望 '$ViVer')"
    }

    Write-Host "[5/6] 打包免安装便携版 ZIP 与单文件 EXE..." -ForegroundColor Cyan
    Copy-Item -LiteralPath $exeSrc -Destination $exeOut -Force

    $stageDir = Join-Path $env:TEMP ("letterdance_portable_stage_" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
    try {
        Copy-Item -LiteralPath $exeSrc -Destination (Join-Path $stageDir "letter_dance.exe") -Force
        Copy-Item -LiteralPath "README.md" -Destination (Join-Path $stageDir "README.md") -Force
        Copy-Item -LiteralPath "LICENSE" -Destination (Join-Path $stageDir "LICENSE") -Force

        # 由主程序直接导出与 src/config.rs 完全一致的默认 config.toml，消除手工模板漂移
        $portableCfg = Join-Path $stageDir "config.toml"
        $genProc = Start-Process -FilePath $exeSrc -ArgumentList "--write-default-config", "`"$portableCfg`"" -Wait -PassThru -WindowStyle Hidden
        if ($genProc.ExitCode -ne 0 -or -not (Test-Path -LiteralPath $portableCfg -PathType Leaf)) {
            throw "主程序导出便携版默认 config.toml 失败 (ExitCode=$($genProc.ExitCode))"
        }

        if (Test-Path -LiteralPath $zipOut) { Remove-Item -LiteralPath $zipOut -Force }
        Compress-Archive -Path (Join-Path $stageDir "*") -DestinationPath $zipOut -Force

        # 便携版 ZIP 内容门禁：确认仅含正式运行文件，不含任何终端脚本
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $zCheck = [System.IO.Compression.ZipFile]::OpenRead($zipOut)
        try {
            $entries = @($zCheck.Entries | ForEach-Object { $_.FullName })
            foreach ($req in @("letter_dance.exe", "config.toml", "README.md", "LICENSE")) {
                if ($entries -notcontains $req) {
                    throw "便携版 ZIP 缺少必需文件: $req"
                }
            }
            $scriptHits = @($entries | Where-Object { $_ -match '\.(bat|cmd|ps1|sh)$' })
            if ($scriptHits.Count -gt 0) {
                throw "便携版 ZIP 不应包含终端脚本: $($scriptHits -join ', ')"
            }
        } finally {
            $zCheck.Dispose()
        }
    } finally {
        Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
    }

    Write-Host "[6/6] 更新校验文件 SHA256SUMS.txt..." -ForegroundColor Cyan
    $shaPath = Join-Path $OutDirFull "SHA256SUMS.txt"
    $newEntries = [ordered]@{}
    foreach ($f in @($setupName, $exeName, $zipName)) {
        $hash = (Get-FileHash -LiteralPath (Join-Path $OutDirFull $f) -Algorithm SHA256).Hash.ToLowerInvariant()
        $newEntries[$f] = "$hash  $f"
    }
    $finalLines = New-Object System.Collections.Generic.List[string]
    foreach ($line in $newEntries.Values) { $finalLines.Add($line) }
    if (Test-Path -LiteralPath $shaPath -PathType Leaf) {
        $existing = [System.IO.File]::ReadAllLines($shaPath, [System.Text.Encoding]::UTF8)
        foreach ($line in $existing) {
            if ([string]::IsNullOrWhiteSpace($line)) { continue }
            $parts = $line -split '\s+', 2
            if ($parts.Count -eq 2) {
                $fname = $parts[1].Trim()
                if (-not $newEntries.Contains($fname) -and (Test-Path -LiteralPath (Join-Path $OutDirFull $fname))) {
                    $finalLines.Add($line)
                }
            }
        }
    }
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllLines($shaPath, $finalLines, $utf8NoBom)

    Write-Host ""
    Write-Host "================ 构建与打包完成 ================" -ForegroundColor Green
    foreach ($f in @($setupOut, $zipOut, $exeOut, $shaPath)) {
        $item = Get-Item -LiteralPath $f
        Write-Host ("  {0,-48} {1,10:N0} bytes" -f $item.Name, $item.Length)
    }
} finally {
    Pop-Location
}
