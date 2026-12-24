# GroveShell Safe Recovery
# Deliberately independent of every GroveShell binary: this script must keep
# working even if the Rust processes are broken, hanging, or missing.

Write-Host "GroveShell Safe Recovery"

$groveshellProcesses = Get-Process -Name "groveshell-*" -ErrorAction SilentlyContinue
if ($groveshellProcesses) {
    Write-Host "Stopping $($groveshellProcesses.Count) groveshell-* process(es)..."
    $groveshellProcesses | Stop-Process -Force
} else {
    Write-Host "No groveshell-* processes found."
}

Start-Sleep -Milliseconds 500

# Restore per-app banners even if every GroveShell binary is unavailable.
$bannerRecord = Join-Path $env:LOCALAPPDATA 'GroveShell\notification-banners.json'
if (Test-Path -LiteralPath $bannerRecord) {
    try {
        $saved = Get-Content -Raw -Encoding UTF8 -LiteralPath $bannerRecord -ErrorAction Stop | ConvertFrom-Json -ErrorAction Stop
        if ($saved -isnot [pscustomobject]) { throw "Invalid banner record" }
        foreach ($app in $saved.PSObject.Properties) {
            if (!$app.Name -or $app.Name -match '[\\/\x00]' -or ($null -ne $app.Value -and $app.Value -ne 1)) {
                throw "Invalid banner entry"
            }
            $key = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Notifications\Settings\$($app.Name)"
            if (!(Test-Path -LiteralPath $key -ErrorAction Stop)) { continue }
            $current = (Get-ItemProperty -LiteralPath $key -ErrorAction Stop).ShowBanner
            if ($null -eq $current -or $current -ne 0) { continue }
            if ($null -eq $app.Value) {
                Remove-ItemProperty -LiteralPath $key -Name ShowBanner -ErrorAction Stop
            } else {
                Set-ItemProperty -LiteralPath $key -Name ShowBanner -Type DWord -Value 1 -ErrorAction Stop
            }
        }
        Remove-Item -LiteralPath $bannerRecord -ErrorAction Stop
        Write-Host "Notification banners restored."
    } catch { Write-Warning "Banner recovery incomplete. Keeping the record for retry. $_" }
}

# GroveShell switches Windows' three- and four-finger touchpad swipes off
# while it runs, and records what they were first. A killed shell never
# puts them back, so this does, from that record: one "Name=value" line
# per setting, "Name=absent" for a value that did not exist.
$gestureRecord = Join-Path $env:LOCALAPPDATA "GroveShell\touchpad-gestures"
if (Test-Path $gestureRecord) {
    $touchpadKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\PrecisionTouchPad"
    foreach ($line in Get-Content $gestureRecord) {
        $name, $value = $line.Trim() -split '=', 2
        if (-not $name -or $name -notmatch '^(Three|Four)FingerSlideEnabled$') { continue }
        if ($value -eq 'absent') {
            Remove-ItemProperty -Path $touchpadKey -Name $name -ErrorAction SilentlyContinue
        } elseif ($value -match '^\d+$') {
            Set-ItemProperty -Path $touchpadKey -Name $name -Value ([int]$value) -Type DWord
        }
    }
    Remove-Item $gestureRecord -ErrorAction SilentlyContinue
    Write-Host "Touchpad gestures restored. Sign out and back in if Windows' swipes do not return."
}

$explorer = Get-Process -Name "explorer" -ErrorAction SilentlyContinue
if (-not $explorer) {
    Write-Host "Explorer is not running. Restarting it..."
    Start-Process "explorer.exe"
    Write-Host "Explorer restarted."
} else {
    Write-Host "Explorer is already running."
}

Write-Host "Recovery complete."
