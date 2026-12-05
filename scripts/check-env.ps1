<#
.SYNOPSIS
    LetterDance Windows 运行环境自检与依赖一键安装脚本。
.DESCRIPTION
    可在未启动或无法启动 letter_dance.exe 时独立检查：
    1. Windows 系统版本与 CPU 架构（Win10 1703+ / 推荐 2004+ / Win11 x64）
    2. Visual C++ 2015-2022 (x64) 运行库状态及 exe 静态/动态 CRT 链接方式
    3. letter_dance.exe 下载锁定标记 (Zone.Identifier) 解除
    4. Direct2D / DirectWrite / UIAutomationCore 系统核心组件
    5. 智能应用控制 (Smart App Control) 与远程会话提示
    6. 同机单实例冲突与 config.toml 动效暂停状态
.PARAMETER Install
    自动尝试安装或修复缺失条件（安装 VC++ x64 运行库、解除锁定、启用暂停的配置）。
.PARAMETER CheckOnly
    仅执行只读环境检测，不询问安装也不修改任何文件或系统状态。
.PARAMETER ExePath
    手动指定要检查的 letter_dance.exe 路径。
#>
[CmdletBinding()]
param(
    [switch]$Install,
    [switch]$CheckOnly,
    [string]$ExePath = ""
)

$ErrorActionPreference = "Continue"

try {
    [Console]::OutputEncoding = [System.Text.Encoding]::UTF8
    $OutputEncoding = [System.Text.Encoding]::UTF8
} catch {}

$VC_REDIST_URL = "https://aka.ms/vs/17/release/vc_redist.x64.exe"
$script:ErrorCount = 0
$script:WarnCount = 0

function Write-ResultLine {
    param(
        [ValidateSet("OK", "WARN", "ERROR", "INFO")]
        [string]$Level,
        [string]$Title,
        [string]$Detail = ""
    )
    switch ($Level) {
        "OK" {
            Write-Host "[正常] " -ForegroundColor Green -NoNewline
            Write-Host $Title
        }
        "WARN" {
            $script:WarnCount++
            Write-Host "[注意] " -ForegroundColor Yellow -NoNewline
            Write-Host $Title
        }
        "ERROR" {
            $script:ErrorCount++
            Write-Host "[缺失] " -ForegroundColor Red -NoNewline
            Write-Host $Title
        }
        "INFO" {
            Write-Host "[提示] " -ForegroundColor Cyan -NoNewline
            Write-Host $Title
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($Detail)) {
        Write-Host "       $Detail" -ForegroundColor Gray
    }
}

function Convert-RvaToFileOffset {
    param(
        [uint32]$Rva,
        [array]$Sections
    )
    foreach ($sec in $Sections) {
        $span = [Math]::Max([uint32]$sec.VirtualSize, [uint32]$sec.RawSize)
        if ($span -eq 0) { continue }
        $start = [uint32]$sec.VirtualAddress
        $end = $start + $span
        if ($Rva -ge $start -and $Rva -lt $end) {
            $delta = $Rva - $start
            if ($delta -lt $sec.RawSize) {
                return [int]($sec.RawPtr + $delta)
            }
        }
    }
    return -1
}

function Read-AsciiCString {
    param(
        [byte[]]$Bytes,
        [int]$Offset
    )
    if ($Offset -lt 0 -or $Offset -ge $Bytes.Length) { return $null }
    $sb = New-Object System.Text.StringBuilder
    $i = $Offset
    while ($i -lt $Bytes.Length -and $Bytes[$i] -ne 0 -and $sb.Length -lt 260) {
        [void]$sb.Append([char]$Bytes[$i])
        $i++
    }
    return $sb.ToString()
}

function Get-PeImportDlls {
    param([string]$Path)
    $result = [ordered]@{
        Success = $false
        Is64Bit = $false
        Imports = @()
        Error   = ""
    }
    try {
        $bytes = [System.IO.File]::ReadAllBytes($Path)
        if ($bytes.Length -lt 256 -or [BitConverter]::ToUInt16($bytes, 0) -ne 0x5A4D) {
            $result.Error = "非有效 MZ/PE 可执行文件"
            return $result
        }
        $pe = [BitConverter]::ToInt32($bytes, 0x3C)
        if ($pe -lt 0 -or ($pe + 24) -gt $bytes.Length) {
            $result.Error = "PE 头偏移越界"
            return $result
        }
        if ([BitConverter]::ToUInt32($bytes, $pe) -ne 0x00004550) {
            $result.Error = "缺少 PE00 签名"
            return $result
        }

        $numSections = [BitConverter]::ToUInt16($bytes, $pe + 6)
        $optSize = [BitConverter]::ToUInt16($bytes, $pe + 20)
        $opt = $pe + 24
        if (($opt + $optSize) -gt $bytes.Length -or $optSize -lt 128) {
            $result.Error = "可选头大小异常"
            return $result
        }
        $magic = [BitConverter]::ToUInt16($bytes, $opt)
        if ($magic -ne 0x020B) {
            $result.Is64Bit = $false
            $result.Error = "仅支持解析 64 位 PE32+ (Magic=0x$($magic.ToString('X')))"
            return $result
        }
        $result.Is64Bit = $true

        $importRva = [BitConverter]::ToUInt32($bytes, $opt + 120)
        $importSize = [BitConverter]::ToUInt32($bytes, $opt + 124)

        $secStart = $opt + $optSize
        $sections = @()
        for ($i = 0; $i -lt $numSections; $i++) {
            $off = $secStart + ($i * 40)
            if (($off + 40) -gt $bytes.Length) { break }
            $sections += [pscustomobject]@{
                VirtualSize    = [BitConverter]::ToUInt32($bytes, $off + 8)
                VirtualAddress = [BitConverter]::ToUInt32($bytes, $off + 12)
                RawSize        = [BitConverter]::ToUInt32($bytes, $off + 16)
                RawPtr         = [BitConverter]::ToUInt32($bytes, $off + 20)
            }
        }

        $dlls = New-Object System.Collections.Generic.List[string]
        if ($importRva -ne 0 -and $importSize -gt 0) {
            $impOff = Convert-RvaToFileOffset -Rva $importRva -Sections $sections
            while ($impOff -ge 0 -and ($impOff + 20) -le $bytes.Length) {
                $nameRva = [BitConverter]::ToUInt32($bytes, $impOff + 12)
                $firstThunk = [BitConverter]::ToUInt32($bytes, $impOff + 16)
                if ($nameRva -eq 0 -and $firstThunk -eq 0) { break }
                $nameOff = Convert-RvaToFileOffset -Rva $nameRva -Sections $sections
                $dllName = Read-AsciiCString -Bytes $bytes -Offset $nameOff
                if (-not [string]::IsNullOrWhiteSpace($dllName)) {
                    $dlls.Add($dllName)
                }
                $impOff += 20
            }
        }

        $result.Success = $true
        $result.Imports = $dlls.ToArray()
        return $result
    } catch {
        $result.Error = $_.Exception.Message
        return $result
    }
}

function Find-ExeInDirectory {
    param([string]$Dir)
    if ([string]::IsNullOrWhiteSpace($Dir)) { return $null }
    $direct = Get-Item -LiteralPath (Join-Path $Dir "letter_dance.exe") -ErrorAction SilentlyContinue
    if ($direct -and -not $direct.PSIsContainer) {
        return $direct.FullName
    }
    $standalone = Get-ChildItem -LiteralPath $Dir -Filter "LetterDance-*-windows-x64.exe" -File -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($standalone) {
        return $standalone.FullName
    }
    return $null
}

function Resolve-TargetExe {
    param([string]$ExplicitPath)
    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        $explicitItem = Get-Item -LiteralPath $ExplicitPath -ErrorAction SilentlyContinue
        if ($explicitItem -and -not $explicitItem.PSIsContainer) {
            return $explicitItem.FullName
        }
        return $null
    }

    # 1. 优先检查脚本所在目录（适配从任意目录运行解压后的 Release 文件夹内 check-env.ps1）
    if (-not [string]::IsNullOrWhiteSpace($PSScriptRoot)) {
        $inScriptDir = Find-ExeInDirectory -Dir $PSScriptRoot
        if ($inScriptDir) { return $inScriptDir }
    }

    # 2. 次选当前工作目录（适配在下载目录直接调用脚本检查当前目录下的 exe）
    $cwd = $null
    try {
        $cwdItem = Get-Item -LiteralPath "." -ErrorAction SilentlyContinue
        if ($cwdItem -and $cwdItem.PSProvider.Name -eq "FileSystem") {
            $cwd = $cwdItem.FullName
            $inCwd = Find-ExeInDirectory -Dir $cwd
            if ($inCwd) { return $inCwd }
        }
    } catch {}

    # 3. 回退源码仓库上级目录及 Cargo target 构建产物
    $buildCandidates = New-Object System.Collections.Generic.List[string]
    if (-not [string]::IsNullOrWhiteSpace($PSScriptRoot)) {
        $parent = Split-Path -Path $PSScriptRoot -Parent
        if (-not [string]::IsNullOrWhiteSpace($parent)) {
            $inParent = Find-ExeInDirectory -Dir $parent
            if ($inParent) { return $inParent }
            $buildCandidates.Add((Join-Path $parent "target\x86_64-pc-windows-msvc\release\letter_dance.exe"))
            $buildCandidates.Add((Join-Path $parent "target\release\letter_dance.exe"))
        }
    }
    if ($cwd) {
        $buildCandidates.Add((Join-Path $cwd "target\x86_64-pc-windows-msvc\release\letter_dance.exe"))
        $buildCandidates.Add((Join-Path $cwd "target\release\letter_dance.exe"))
    }

    foreach ($cand in $buildCandidates) {
        $item = Get-Item -LiteralPath $cand -ErrorAction SilentlyContinue
        if ($item -and -not $item.PSIsContainer) {
            return $item.FullName
        }
    }
    return $null
}

function Test-VcRedistX64 {
    $regPath = "HKLM:\SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64"
    $dllPath = Join-Path $env:WINDIR "System32\vcruntime140.dll"
    $installed = $false
    $version = ""
    if (Test-Path $regPath) {
        try {
            $props = Get-ItemProperty -Path $regPath -ErrorAction Stop
            if ($props.Installed -eq 1) {
                $installed = $true
                if ($null -ne $props.Major -and $null -ne $props.Minor -and $null -ne $props.Bld) {
                    $version = "v$($props.Major).$($props.Minor).$($props.Bld)"
                } elseif ($props.Version) {
                    $version = [string]$props.Version
                }
            }
        } catch {}
    }
    $dllExists = Test-Path -LiteralPath $dllPath -PathType Leaf
    return [pscustomobject]@{
        Installed = ($installed -or $dllExists)
        RegFound  = $installed
        DllExists = $dllExists
        Version   = $version
    }
}

function Install-VcRedistX64 {
    Write-Host ""
    Write-Host ">>> 正在安装 Visual C++ 2015-2022 (x64) 运行库..." -ForegroundColor Cyan

    $wingetPath = $null
    $wg = Get-Command "winget.exe" -ErrorAction SilentlyContinue
    if ($wg) {
        $wingetPath = $wg.Source
    } else {
        $localWinget = Join-Path $env:LOCALAPPDATA "Microsoft\WindowsApps\winget.exe"
        if (Test-Path -LiteralPath $localWinget -PathType Leaf) { $wingetPath = $localWinget }
    }

    if ($wingetPath) {
        Write-Host "正在调用 winget 安装 Microsoft.VCRedist.2015+.x64 ..." -ForegroundColor Gray
        & $wingetPath install --id Microsoft.VCRedist.2015+.x64 --source winget --exact --accept-source-agreements --accept-package-agreements
        if ($LASTEXITCODE -eq 0) {
            Write-Host "winget 安装命令已返回成功。" -ForegroundColor Green
            return $true
        }
        Write-Host "winget 安装未完成 (退出码 $LASTEXITCODE)，将改用微软官方安装包直链下载..." -ForegroundColor Yellow
    }

    $tmpInstaller = Join-Path $env:TEMP "vc_redist.x64.exe"
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        Write-Host "正在从微软官方地址下载：$VC_REDIST_URL" -ForegroundColor Gray
        Invoke-WebRequest -Uri $VC_REDIST_URL -OutFile $tmpInstaller -UseBasicParsing -ErrorAction Stop
        $len = (Get-Item -LiteralPath $tmpInstaller).Length
        if ($len -lt 1048576) {
            throw "下载文件体积异常 ($len bytes)"
        }
        Write-Host "下载完成，正在启动安装程序（如有 UAC 弹窗请点击「是」）..." -ForegroundColor Gray
        $proc = Start-Process -FilePath $tmpInstaller -ArgumentList "/install", "/passive", "/norestart" -Wait -PassThru
        if ($proc.ExitCode -eq 0 -or $proc.ExitCode -eq 3010) {
            Write-Host "VC++ x64 运行库安装成功！" -ForegroundColor Green
            return $true
        }
        Write-Host "安装程序退出码：$($proc.ExitCode)" -ForegroundColor Yellow
        return $false
    } catch {
        Write-Host "自动下载/安装失败：$($_.Exception.Message)" -ForegroundColor Red
        Write-Host "请手动打开浏览器下载并安装微软官方安装包：$VC_REDIST_URL" -ForegroundColor Yellow
        return $false
    } finally {
        if (Test-Path -LiteralPath $tmpInstaller) {
            Remove-Item -LiteralPath $tmpInstaller -Force -ErrorAction SilentlyContinue
        }
    }
}

Write-Host "============================================================" -ForegroundColor Cyan
Write-Host "         LetterDance Windows 运行环境诊断工具" -ForegroundColor Cyan
Write-Host "   (安装 Setup.exe 或单文件版即可直接用，无需安装 Rust/VS/VC++)" -ForegroundColor Cyan
Write-Host "============================================================" -ForegroundColor Cyan
Write-Host ""

# 1. 系统版本与架构
$is64Os = [System.Environment]::Is64BitOperatingSystem
$procArch = "$env:PROCESSOR_ARCHITECTURE $env:PROCESSOR_ARCHITEW6432".Trim()
$isArm64 = $procArch -match "ARM64"
$ntPath = "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion"
$ntProps = Get-ItemProperty -Path $ntPath -ErrorAction SilentlyContinue
$majorVer = if ($ntProps.CurrentMajorVersionNumber) { [int]$ntProps.CurrentMajorVersionNumber } else { [System.Environment]::OSVersion.Version.Major }
$buildVer = if ($ntProps.CurrentBuildNumber) { [int]$ntProps.CurrentBuildNumber } else { [System.Environment]::OSVersion.Version.Build }
$dispVer = if ($ntProps.DisplayVersion) { [string]$ntProps.DisplayVersion } elseif ($ntProps.ReleaseId) { [string]$ntProps.ReleaseId } else { "" }
$ubrVer = if ($null -ne $ntProps.UBR) { ".$($ntProps.UBR)" } else { "" }
$winName = if ($majorVer -eq 10 -and $buildVer -ge 22000) { "Windows 11" } else { "Windows $majorVer" }
$osSummary = "$winName (Build $buildVer$ubrVer$(if ($dispVer) { " / $dispVer" }))"

if (-not $is64Os) {
    Write-ResultLine -Level "ERROR" -Title "检测到 32 位系统，当前构建仅支持 64 位 Windows (x64)" -Detail $osSummary
} elseif ($majorVer -gt 10 -or ($majorVer -eq 10 -and $buildVer -ge 19041)) {
    $armNote = if ($isArm64) { "；当前为 ARM64 主机（通过 x64 模拟层运行）" } else { "" }
    Write-ResultLine -Level "OK" -Title "系统版本与架构满足要求：$osSummary$armNote"
} elseif ($majorVer -eq 10 -and $buildVer -ge 15063) {
    Write-ResultLine -Level "WARN" -Title "系统版本偏早：$osSummary" -Detail "可基本启动，但 WDA_EXCLUDEFROMCAPTURE 防截屏隔离需要 Win10 2004 (Build 19041)+。"
} else {
    Write-ResultLine -Level "ERROR" -Title "系统版本过旧：$osSummary" -Detail "需要 Windows 10 1703 (Build 15063) 及以上 64 位系统（推荐 Win10 2004+ / Win11）。"
}

# 2. 检查目标 exe、CRT 链接方式与下载锁定标记
$targetExe = Resolve-TargetExe -ExplicitPath $ExePath
$needsDynamicCrt = $false
$hasStaticCrt = $false
$hasMotw = $false
if ($targetExe) {
    $peInfo = Get-PeImportDlls -Path $targetExe
    if ($peInfo.Success) {
        $vcImports = @($peInfo.Imports | Where-Object { $_ -match "^vcruntime140" })
        if ($vcImports.Count -gt 0) {
            $needsDynamicCrt = $true
            Write-ResultLine -Level "INFO" -Title "目标程序：$targetExe" -Detail "CRT 链接模式：动态链接（导入 $($vcImports -join ', ')，强依赖系统 VC++ x64 运行库）"
        } else {
            $hasStaticCrt = $true
            Write-ResultLine -Level "OK" -Title "零外部依赖，已静态内置运行库 (+crt-static)：$targetExe" -Detail "导入表中无 VCRUNTIME140.dll，纯净 Windows 10/11 安装后即可直接运行，无需任何编译或运行库环境。"
        }
    } else {
        Write-ResultLine -Level "WARN" -Title "找到程序但无法解析 PE 导入表：$targetExe" -Detail $peInfo.Error
    }

    $zoneStream = Get-Item -LiteralPath $targetExe -Stream "Zone.Identifier" -ErrorAction SilentlyContinue
    if ($zoneStream) {
        $hasMotw = $true
        Write-ResultLine -Level "WARN" -Title "程序文件带有「来自互联网」下载安全锁定 (Zone.Identifier)" -Detail "部分电脑的 SmartScreen 会因此弹窗阻止或限制运行。"
    } else {
        Write-ResultLine -Level "OK" -Title "程序文件无下载安全锁定标记"
    }
} else {
    Write-ResultLine -Level "INFO" -Title "未在当前目录自动定位到 letter_dance.exe，仅检查系统运行环境" -Detail "可将本脚本放在程序同目录，或传参 -ExePath <路径>。"
}

# 3. 检查运行库必要性（仅针对旧版动态链接构建；新版 +crt-static 零外部依赖）
$vcState = Test-VcRedistX64
if ($hasStaticCrt) {
    $hostNote = if ($vcState.Installed) { "主机亦自带 $($vcState.Version)" } else { "主机未装 VC++ 运行库，但本静态版完全不需要" }
    Write-ResultLine -Level "OK" -Title "无需额外安装 VC++ / Rust / VS 等外部环境" -Detail "仅开发源码二次编译才需要 Rust/VS，普通用户安装即用。（$hostNote）"
} elseif ($vcState.Installed) {
    $verLabel = if ($vcState.Version) { $vcState.Version } else { "System32\vcruntime140.dll 就绪" }
    Write-ResultLine -Level "OK" -Title "Visual C++ 2015-2022 (x64) 运行库已安装 ($verLabel)"
} elseif ($needsDynamicCrt) {
    Write-ResultLine -Level "ERROR" -Title "缺少 Visual C++ 2015-2022 (x64) 运行库！" -Detail "当前检测到旧版动态链接 exe，建议直接下载最新 Setup.exe 或安装 VC++ x64 运行库。"
} else {
    Write-ResultLine -Level "INFO" -Title "系统未预装 VC++ x64 运行库（新版 Setup.exe / 单文件版已静态内置，可直接运行）"
}

# 4. 检查 Windows 系统自带 6 项核心组件
$sys32 = Join-Path $env:WINDIR "System32"
$missingSysDlls = @()
foreach ($dll in @("d2d1.dll", "dwrite.dll", "UIAutomationCore.dll", "oleacc.dll", "imm32.dll", "shcore.dll")) {
    if (-not (Test-Path -LiteralPath (Join-Path $sys32 $dll) -PathType Leaf)) {
        $missingSysDlls += $dll
    }
}
if ($missingSysDlls.Count -eq 0) {
    Write-ResultLine -Level "OK" -Title "Direct2D / DirectWrite / UIA / IME 系统内置核心组件全部就绪 (6/6)"
} else {
    Write-ResultLine -Level "ERROR" -Title "System32 缺少系统核心组件：$($missingSysDlls -join ', ')" -Detail "请用管理员终端运行 sfc /scannow 修复精简或受损的 Windows 组件。"
}

# 5. 智能应用控制 & 远程桌面会话
$sacReg = Get-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Control\CI\Policy" -Name "VerifiedAndReputablePolicyState" -ErrorAction SilentlyContinue
if ($null -ne $sacReg -and $sacReg.VerifiedAndReputablePolicyState -eq 1) {
    Write-ResultLine -Level "WARN" -Title "Windows 智能应用控制 (Smart App Control) 处于强制拦截模式" -Detail "未商业签名程序可能被拦截。无法通过脚本自动关闭，请右键解除锁定或在 Windows 安全中心查看状态。"
} else {
    Write-ResultLine -Level "OK" -Title "未检测到智能应用控制强制拦截策略"
}

$sessionName = if ($env:SESSIONNAME) { $env:SESSIONNAME } else { "Console" }
if ($sessionName -match "^(RDP|ICA)-") {
    Write-ResultLine -Level "WARN" -Title "当前处于远程桌面会话 ($sessionName)" -Detail "LetterDance 启用了 WDA_EXCLUDEFROMCAPTURE 防截屏，远程画面看不见浮层且远程按键会被过滤！"
} else {
    Write-ResultLine -Level "OK" -Title "当前为本地桌面会话 ($sessionName)"
}

# 6. 检查后台冲突进程 & config.toml 状态
$runningProcs = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.ProcessName -eq "letter_dance" -or ($_.ProcessName -like "LetterDance-*" -and $_.ProcessName -notlike "*-Setup") })
if ($runningProcs.Count -gt 0) {
    $procIds = ($runningProcs | ForEach-Object { $_.Id }) -join ", "
    Write-ResultLine -Level "WARN" -Title "检测到已有 LetterDance 正在运行 (PID: $procIds)" -Detail "在旧实例未退出时再右键 exe 点「以管理员身份运行」会因单实例互斥锁立即静默退出！"
} else {
    Write-ResultLine -Level "OK" -Title "无重复后台进程冲突"
}

$cfgPath = $null
if ($targetExe) {
    $portableCfg = Join-Path (Split-Path -Path $targetExe -Parent) "config.toml"
    if (Test-Path -LiteralPath $portableCfg -PathType Leaf) { $cfgPath = $portableCfg }
}
if (-not $cfgPath -and $env:APPDATA) {
    $appdataCfg = Join-Path $env:APPDATA "LetterDance\config.toml"
    if (Test-Path -LiteralPath $appdataCfg -PathType Leaf) { $cfgPath = $appdataCfg }
}
$configPaused = $false
$cfgClean = ""
if ($cfgPath) {
    $cfgRaw = [System.IO.File]::ReadAllText($cfgPath, [System.Text.Encoding]::UTF8)
    $cfgClean = if ($cfgRaw) { $cfgRaw.TrimStart([char]0xFEFF) } else { "" }
    if ($cfgClean -match "(?m)^\s*enabled\s*=\s*false\b") {
        $configPaused = $true
        Write-ResultLine -Level "WARN" -Title "配置文件当前处于暂停状态 (enabled = false)：$cfgPath" -Detail "启用总开关被关闭，打字将没有任何动画效果。"
    } else {
        Write-ResultLine -Level "OK" -Title "配置文件状态正常：$cfgPath"
    }
} else {
    Write-ResultLine -Level "INFO" -Title "尚未生成 config.toml（首次正常启动时会自动创建）"
}

# 7. 自动安装/修复环节（仅在非 -CheckOnly 时执行）
if (-not $CheckOnly) {
    if ($hasMotw -and $targetExe) {
        $doUnblock = $Install.IsPresent
        if (-not $doUnblock) {
            Write-Host ""
            $ans = Read-Host "是否立即解除 $targetExe 的下载安全锁定？[Y/n]"
            $doUnblock = ([string]::IsNullOrWhiteSpace($ans) -or $ans -match "^[Yy]")
        }
        if ($doUnblock) {
            try {
                Unblock-File -LiteralPath $targetExe -ErrorAction Stop
                $script:WarnCount = [Math]::Max(0, $script:WarnCount - 1)
                Write-Host "已解除下载安全锁定。" -ForegroundColor Green
            } catch {
                Write-Host "自动解除锁定失败：$($_.Exception.Message)" -ForegroundColor Red
            }
        }
    }

    if (-not $vcState.Installed -and $needsDynamicCrt) {
        $doVc = $Install.IsPresent
        if (-not $doVc) {
            Write-Host ""
            $ans = Read-Host "检测到旧版动态链接程序缺少 VC++ 2015-2022 (x64) 运行库，是否立即自动安装？[Y/n]"
            $doVc = ([string]::IsNullOrWhiteSpace($ans) -or $ans -match "^[Yy]")
        }
        if ($doVc) {
            $ok = Install-VcRedistX64
            if ($ok) {
                $vcAfter = Test-VcRedistX64
                if ($vcAfter.Installed) {
                    $script:ErrorCount = [Math]::Max(0, $script:ErrorCount - 1)
                }
            }
        }
    }

    if ($configPaused -and $cfgPath) {
        $doEnable = $Install.IsPresent
        if (-not $doEnable) {
            Write-Host ""
            $ans = Read-Host "检测到 config.toml 中 enabled = false（动效已暂停），是否一键改为 true？[Y/n]"
            $doEnable = ([string]::IsNullOrWhiteSpace($ans) -or $ans -match "^[Yy]")
        }
        if ($doEnable) {
            try {
                $newText = [regex]::Replace($cfgClean, "(?m)^(\s*enabled\s*=\s*)false\b", '${1}true')
                $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
                [System.IO.File]::WriteAllText($cfgPath, $newText, $utf8NoBom)
                $script:WarnCount = [Math]::Max(0, $script:WarnCount - 1)
                Write-Host "已将 config.toml 的 enabled 恢复为 true（若程序已在运行请在托盘菜单点「重新加载配置」）。" -ForegroundColor Green
            } catch {
                Write-Host "修改 config.toml 失败：$($_.Exception.Message)" -ForegroundColor Red
            }
        }
    }

    if ($runningProcs.Count -gt 0 -and -not $Install) {
        Write-Host ""
        $ans = Read-Host "是否结束正在运行的旧 LetterDance 进程以便干净重启？[y/N]"
        if ($ans -match "^[Yy]") {
            $runningProcs | Stop-Process -Force -ErrorAction SilentlyContinue
            $script:WarnCount = [Math]::Max(0, $script:WarnCount - 1)
            Write-Host "已结束旧进程，现在可重新双击或以管理员身份启动程序。" -ForegroundColor Green
        }
    }
}

Write-Host ""
Write-Host "------------------------------------------------------------" -ForegroundColor DarkGray
Write-Host "检查总结：异常/缺失 $($script:ErrorCount) 项，注意 $($script:WarnCount) 项。" -ForegroundColor Cyan
Write-Host ""
Write-Host "【如果程序已能启动但个别软件内看不到特效，常见原因说明】： " -ForegroundColor Yellow
Write-Host "  1. 右键托盘图标 ->「运行状态与故障诊断…」，直接查看 5 阶段实测计数与拦截原因。"
Write-Host "  2. 若正在用 ToDesk / 向日葵 / RDP 远程桌面查看：可在上述诊断面板一键开启「允许远程/录屏画面显示动效」。"
Write-Host "  3. 若曾「以管理员运行」却没退出旧图标：再次双击 exe 已支持自动唤醒，或用诊断窗「以管理员身份重启」。"
Write-Host "  4. 若提示物理按键为 0（被 360 / 火绒 / 电脑管家 / 反作弊拦截）：将 letter_dance.exe 加入信任白名单。"
Write-Host "  5. 默认参数已设为清晰可见幅度 (340ms / 13px)，可在试打体验窗内随时拖动滑块调节。"
Write-Host ""

if ($script:ErrorCount -gt 0) {
    exit 1
} else {
    exit 0
}
