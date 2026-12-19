#Requires -Version 5.1
[CmdletBinding()]
param(
    [string] $Version,
    [string] $InstallDir
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    throw 'This installer requires Windows. On Linux or WSL, use install.sh.'
}

function Get-ReleaseArchitecture {
    try {
        # Query the machine architecture even when this shell runs under emulation.
        $processor = Get-CimInstance -ClassName Win32_Processor -Property Architecture |
            Select-Object -First 1
        switch ($processor.Architecture) {
            9  { return 'x86_64' }
            12 { return 'aarch64' }
        }
    }
    catch {
        # The environment is also available when the WMI service is unavailable.
    }

    $architecture = $env:PROCESSOR_ARCHITEW6432
    if (-not $architecture) {
        $architecture = $env:PROCESSOR_ARCHITECTURE
    }
    switch ($architecture) {
        'AMD64' { return 'x86_64' }
        'ARM64' { return 'aarch64' }
        default { throw "Unsupported Windows architecture: $architecture" }
    }
}

function Get-ReleaseHash([string] $Manifest, [string] $Asset) {
    $pattern = '\A([0-9a-fA-F]{64})[ \t]+\*?' + [regex]::Escape($Asset) + '\z'
    $hashes = @(foreach ($line in Get-Content -LiteralPath $Manifest) {
        $entry = [regex]::Match($line, $pattern)
        if ($entry.Success) {
            $entry.Groups[1].Value
        }
    })
    if ($hashes.Count -ne 1) {
        throw "Expected exactly one SHA-256 entry for $Asset."
    }
    return $hashes[0]
}

function Expand-ReleaseExecutable([string] $Archive, [string] $EntryName, [string] $Destination) {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::OpenRead($Archive)
    try {
        $entries = @($zip.Entries | Where-Object { $_.FullName -ceq $EntryName })
        if ($entries.Count -ne 1) {
            throw "Expected exactly one $EntryName in the release archive."
        }
        [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entries[0], $Destination)
    }
    finally {
        $zip.Dispose()
    }
}

function Get-PathWithInstallDir(
    [string] $PathValue, [string] $Directory, [bool] $ExpandEntries, [bool] $KeepOriginalEntry
) {
    if (-not $PathValue) {
        return $Directory
    }
    $target = $Directory.Replace('/', '\').TrimEnd('\')
    $preferred = $Directory
    $matched = $false
    $otherEntries = foreach ($part in $PathValue.Split(';')) {
        $normalized = $part.Trim().Trim('"')
        if ($ExpandEntries) {
            $normalized = [Environment]::ExpandEnvironmentVariables($normalized)
        }
        $normalized = $normalized.Replace('/', '\').TrimEnd('\')
        if ([StringComparer]::OrdinalIgnoreCase.Equals($normalized, $target)) {
            if ($KeepOriginalEntry -and -not $matched) {
                $preferred = $part
            }
            $matched = $true
        }
        else {
            $part
        }
    }
    return (@($preferred) + $otherEntries) -join ';'
}

function Send-UserEnvironmentChange {
    try {
        if (-not ('BoxTui.Installer.NativeMethods' -as [type])) {
            Add-Type -Namespace BoxTui.Installer -Name NativeMethods -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("user32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode)]
public static extern System.IntPtr SendMessageTimeout(
    System.IntPtr window, uint message, System.UIntPtr wParam, string lParam,
    uint flags, uint timeout, out System.UIntPtr result);
'@
        }
        $result = [UIntPtr]::Zero
        # HWND_BROADCAST, WM_SETTINGCHANGE, SMTO_ABORTIFHUNG.
        [void] [BoxTui.Installer.NativeMethods]::SendMessageTimeout(
            [IntPtr] 0xffff, 0x001a, [UIntPtr]::Zero, 'Environment', 2, 100, [ref] $result
        )
    }
    catch {
        Write-Verbose "Could not notify existing Windows processes of the new user PATH: $_"
    }
}

function Add-InstallDirToPath([string] $Directory) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    try {
        $original = $key.GetValue(
            'Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames
        )
        $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
        if ($null -ne $original) {
            $kind = $key.GetValueKind('Path')
        }
        if ($kind -notin @([Microsoft.Win32.RegistryValueKind]::String, [Microsoft.Win32.RegistryValueKind]::ExpandString)) {
            throw 'The user PATH has an unsupported registry value type.'
        }
        $expand = $kind -eq [Microsoft.Win32.RegistryValueKind]::ExpandString
        if ($expand -and [Environment]::ExpandEnvironmentVariables($Directory) -cne $Directory) {
            throw 'The installation path contains an environment reference that would change in PATH.'
        }
        $updated = Get-PathWithInstallDir $original $Directory $expand $true
        $changed = $updated -cne $original
        if ($changed) {
            $key.SetValue('Path', $updated, $kind)
        }
    }
    finally {
        $key.Dispose()
    }

    $env:Path = Get-PathWithInstallDir $env:Path $Directory $false $false
    if ($changed) {
        Send-UserEnvironmentChange
    }
}

if (-not $InstallDir) {
    if (-not $env:LOCALAPPDATA) {
        throw 'Set -InstallDir when LOCALAPPDATA is unavailable.'
    }
    $InstallDir = Join-Path $env:LOCALAPPDATA 'Programs\boxtui'
}
$InstallDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($InstallDir)
if ($InstallDir.Contains(';')) {
    throw 'The installation path must not contain a PATH separator (;).'
}
$architecture = Get-ReleaseArchitecture

$repository = 'unkindledfire/singbox-tui'
$tls = [Net.ServicePointManager]::SecurityProtocol
$staging = $null
$preserveStaging = $false
try {
    if ($PSVersionTable.PSVersion.Major -eq 5) {
        [Net.ServicePointManager]::SecurityProtocol = $tls -bor [Net.SecurityProtocolType]::Tls12
    }
    if (-not $Version) {
        $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$repository/releases/latest" -UseBasicParsing
        $Version = $release.tag_name
    }
    if ($Version -cnotmatch '\Av[0-9]+\.[0-9]+\.[0-9]+\z') {
        throw 'Expected a stable version tag such as v1.0.0.'
    }

    $package = "boxtui-$Version-windows-$architecture"
    $asset = "$package.zip"
    $releaseUrl = "https://github.com/$repository/releases/download/$Version"
    $staging = Join-Path $InstallDir ('.install-' + [guid]::NewGuid().ToString('N'))
    [void] [IO.Directory]::CreateDirectory($staging)
    $archive = Join-Path $staging $asset
    $manifest = Join-Path $staging 'SHA256SUMS'
    $executable = Join-Path $staging 'boxtui.exe'
    $destination = Join-Path $InstallDir 'boxtui.exe'

    Write-Host "Downloading $asset ..."
    Invoke-WebRequest -Uri "$releaseUrl/SHA256SUMS" -UseBasicParsing -OutFile $manifest
    $expected = Get-ReleaseHash $manifest $asset
    Invoke-WebRequest -Uri "$releaseUrl/$asset" -UseBasicParsing -OutFile $archive
    $actual = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash
    if ($actual -ne $expected) {
        throw "SHA-256 verification failed for $asset."
    }

    Expand-ReleaseExecutable $archive "$package/boxtui.exe" $executable
    $versionOutput = & $executable --version
    if ($LASTEXITCODE -ne 0 -or ($versionOutput | Out-String).Trim() -cne "boxtui $($Version.Substring(1))") {
        throw 'The downloaded executable failed its version check.'
    }

    if ([IO.File]::Exists($destination)) {
        $backup = Join-Path $staging 'previous.exe'
        try {
            [IO.File]::Replace($executable, $destination, $backup)
        }
        catch {
            if ([IO.File]::Exists($backup) -and -not [IO.File]::Exists($destination)) {
                try {
                    [IO.File]::Move($backup, $destination)
                }
                catch {
                    $preserveStaging = $true
                    Write-Warning "Previous executable kept at $backup."
                }
            }
            throw
        }
    }
    else {
        [IO.File]::Move($executable, $destination)
    }

    Add-InstallDirToPath $InstallDir
    Write-Host "Installed boxtui $Version to $destination"
    Write-Host 'Run: boxtui'
}
finally {
    if ($PSVersionTable.PSVersion.Major -eq 5) {
        [Net.ServicePointManager]::SecurityProtocol = $tls
    }
    if ($staging -and -not $preserveStaging -and [IO.Directory]::Exists($staging)) {
        Remove-Item -LiteralPath $staging -Recurse -Force -ErrorAction SilentlyContinue
    }
}
