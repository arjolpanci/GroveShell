# Draws the installer's wizard pictures from media\logo.png and copies the
# app icon the settings build generated, into target\installer-assets.
# Run after `cargo build --release` (the icon comes out of that build) and
# before iscc. Nothing it makes is committed: it all follows the logo.
#
#   powershell -File installer\make-assets.ps1 [-Profile release]

param([string]$Profile = 'release')

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

$repo = Split-Path -Parent $PSScriptRoot
$out = Join-Path $repo 'target\installer-assets'
New-Item -ItemType Directory -Force $out | Out-Null
$logo = [System.Drawing.Image]::FromFile((Join-Path $repo 'media\logo.png'))

# A deeper shade of the logo's teal, so the badge stands out against it,
# darkening toward the bottom of the side panel.
$teal = [System.Drawing.Color]::FromArgb(0x1C, 0x47, 0x42)
$deep = [System.Drawing.Color]::FromArgb(0x0F, 0x2A, 0x27)
$leaf = [System.Drawing.Color]::FromArgb(0x9B, 0xDF, 0xB8)

function New-Canvas([int]$w, [int]$h) {
    $bmp = New-Object System.Drawing.Bitmap $w, $h, ([System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = 'AntiAlias'
    $g.InterpolationMode = 'HighQualityBicubic'
    $g.PixelOffsetMode = 'HighQuality'
    $g.TextRenderingHint = 'AntiAliasGridFit'
    return $bmp, $g
}

# The tall picture on the Welcome and Finished pages: the logo on a teal
# gradient, the name under it.
foreach ($scale in 100, 125, 150, 175, 200) {
    $w = [int][math]::Round(164 * $scale / 100)
    $h = [int][math]::Round(314 * $scale / 100)
    $bmp, $g = New-Canvas $w $h
    $rect = New-Object System.Drawing.Rectangle 0, 0, $w, $h
    $brush = New-Object System.Drawing.Drawing2D.LinearGradientBrush $rect, $teal, $deep, 90.0
    $g.FillRectangle($brush, $rect)

    $size = [int]($w * 0.62)
    $g.DrawImage($logo, [int](($w - $size) / 2), [int]($h * 0.26), $size, $size)

    $font = New-Object System.Drawing.Font 'Segoe UI Semibold', ([single](13 * $scale / 100)), ([System.Drawing.FontStyle]::Regular), ([System.Drawing.GraphicsUnit]::Point)
    $format = New-Object System.Drawing.StringFormat
    $format.Alignment = 'Center'
    $textTop = [single]($h * 0.26 + $size + 14 * $scale / 100)
    $g.DrawString('GroveShell', $font, (New-Object System.Drawing.SolidBrush $leaf), (New-Object System.Drawing.RectangleF 0, $textTop, $w, ($h - $textTop)), $format)

    $g.Dispose()
    $bmp.Save((Join-Path $out "wizard-$scale.bmp"), [System.Drawing.Imaging.ImageFormat]::Bmp)
    $bmp.Dispose()
}

# The small picture in the header of the inner pages, on the header's
# white.
foreach ($scale in 100, 125, 150, 175, 200) {
    $s = [int][math]::Round(55 * $scale / 100)
    $bmp, $g = New-Canvas $s $s
    $g.Clear([System.Drawing.Color]::White)
    $g.DrawImage($logo, 0, 0, $s, $s)
    $g.Dispose()
    $bmp.Save((Join-Path $out "wizard-small-$scale.bmp"), [System.Drawing.Imaging.ImageFormat]::Bmp)
    $bmp.Dispose()
}
$logo.Dispose()

# The icon groveshell-settings' build script made from the same logo.
$icon = Get-ChildItem (Join-Path $repo "target\$Profile\build") -Filter icon.ico -Recurse |
    Where-Object { $_.DirectoryName -like '*groveshell-settings-*' } |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $icon) { throw "No icon.ico under target\$Profile\build; run cargo build --$Profile first." }
Copy-Item $icon.FullName (Join-Path $out 'groveshell.ico') -Force

Write-Host "Installer assets written to $out"
