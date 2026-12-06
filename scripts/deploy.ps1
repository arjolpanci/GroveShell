# Builds GroveShell in release mode and installs it into Program Files,
# with the file search service: the copy that file search works from.
#
#   .\scripts\deploy.ps1
#
# Stops a running GroveShell first (the installed executables can't be
# replaced while they run), asks for administrator rights once to copy the
# files and install or restart the service, then starts the installed
# copy. Run it again after every change you want to try with file search.

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
$release = Join-Path $repoRoot 'target\release'
$installDir = Join-Path $env:ProgramFiles 'GroveShell'

Add-Type @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public class GroveDeploy {
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr lp);
    public delegate bool EnumProc(IntPtr hwnd, IntPtr lp);
    [DllImport("user32.dll")] public static extern int GetClassName(IntPtr hwnd, StringBuilder sb, int max);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hwnd, uint msg, IntPtr wp, IntPtr lp);
}
"@

# The UI is closed with WM_CLOSE so it gives the taskbar back; everything
# else is stopped outright.
function Stop-GroveShell {
    $cb = {
        param($hwnd, $lp)
        $sb = New-Object System.Text.StringBuilder 256
        [GroveDeploy]::GetClassName($hwnd, $sb, 256) | Out-Null
        if ($sb.ToString() -eq 'GroveShellBar') {
            [GroveDeploy]::PostMessage($hwnd, 0x10, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
        }
        return $true
    }
    [GroveDeploy]::EnumWindows($cb, [IntPtr]::Zero) | Out-Null
    # The UI gives the taskbar back within about a second, then restores
    # the touchpad gestures, which has taken over two seconds on its own.
    $deadline = (Get-Date).AddSeconds(10)
    while ((Get-Date) -lt $deadline -and (Get-Process -Name 'groveshell-ui' -ErrorAction SilentlyContinue)) {
        Start-Sleep -Milliseconds 100
    }
    $remaining = Get-Process -Name 'groveshell-*' -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -ne 'groveshell-indexer' }
    if ($remaining) {
        $remaining | Stop-Process -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 300
        # A killed UI leaves the taskbar auto-hiding; the cli replays what
        # it recorded. Whichever copy exists will do.
        if ($remaining.Name -contains 'groveshell-ui') {
            $restorer = @((Join-Path $installDir 'groveshell-cli.exe'), (Join-Path $release 'groveshell-cli.exe')) |
                Where-Object { Test-Path $_ } | Select-Object -First 1
            if ($restorer) { & $restorer restore-taskbar | Out-Null }
        }
    }
}

Write-Host "Stopping GroveShell..."
Stop-GroveShell

Write-Host "Building release..."
cargo build --release --workspace --manifest-path (Join-Path $repoRoot 'Cargo.toml')
if ($LASTEXITCODE -ne 0) { Write-Error "Build failed."; exit 1 }

$cli = Join-Path $release 'groveshell-cli.exe'
$installed = $null -ne (Get-Service -Name 'GroveShellIndexer' -ErrorAction SilentlyContinue)
if ($installed) {
    $arguments = "update --source `"$release`""
    Write-Host "Updating the installed copy (administrator prompt)..."
} else {
    $sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $arguments = "install --source `"$release`" --user-sid $sid"
    Write-Host "Installing into $installDir (administrator prompt)..."
}
$proc = Start-Process -FilePath $cli -ArgumentList $arguments -Verb RunAs -Wait -PassThru -WindowStyle Hidden
if ($proc.ExitCode -ne 0) {
    Write-Error "Install step failed (exit $($proc.ExitCode)); see the cli log in $env:LOCALAPPDATA\GroveShell\logs."
    exit 1
}

# If GroveShell starts with Windows, start the installed copy from now on.
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
if (Get-ItemProperty -Path $runKey -Name 'GroveShell' -ErrorAction SilentlyContinue) {
    Set-ItemProperty -Path $runKey -Name 'GroveShell' -Value "`"$installDir\groveshell-settings.exe`""
}

Write-Host "Starting the installed GroveShell..."
Start-Process -FilePath (Join-Path $installDir 'groveshell-settings.exe')
Write-Host "Done."
