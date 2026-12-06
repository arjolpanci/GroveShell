# Draws the installer's wizard pictures and its icon from media\logo.png
# into target\installer-assets. Run before iscc. Nothing it makes is
# committed: it all follows the logo.
#
#   powershell -File installer\make-assets.ps1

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
# The setup program's icon, from the same logo. Made here rather than
# taken from the settings build, whose output folder is cargo's business.
# The usual .ico layout: 32-bit bitmaps for the small sizes, a PNG for
# 256 (small PNG entries are not read everywhere).
$sizes = 16, 24, 32, 48, 64, 256
$pngs = foreach ($s in $sizes) {
    $bmp = New-Object System.Drawing.Bitmap $s, $s, ([System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.InterpolationMode = 'HighQualityBicubic'
    $g.PixelOffsetMode = 'HighQuality'
    $g.DrawImage($logo, 0, 0, $s, $s)
    $g.Dispose()
    $stream = New-Object System.IO.MemoryStream
    if ($s -ge 256) {
        $bmp.Save($stream, [System.Drawing.Imaging.ImageFormat]::Png)
    } else {
        # BITMAPINFOHEADER (height doubled: image plus mask), BGRA rows
        # bottom-up, then an all-clear AND mask padded to 4-byte rows.
        $bw = New-Object System.IO.BinaryWriter $stream
        $bw.Write([uint32]40); $bw.Write([int32]$s); $bw.Write([int32]($s * 2))
        $bw.Write([uint16]1); $bw.Write([uint16]32); $bw.Write([uint32]0)
        $bw.Write([uint32]0); $bw.Write([int32]0); $bw.Write([int32]0); $bw.Write([uint32]0); $bw.Write([uint32]0)
        for ($y = $s - 1; $y -ge 0; $y--) {
            for ($x = 0; $x -lt $s; $x++) {
                $c = $bmp.GetPixel($x, $y)
                $bw.Write([byte]$c.B); $bw.Write([byte]$c.G); $bw.Write([byte]$c.R); $bw.Write([byte]$c.A)
            }
        }
        $maskRow = [int]([math]::Ceiling($s / 32) * 4)
        $bw.Write((New-Object byte[] ($maskRow * $s)))
        $bw.Flush()
    }
    $bmp.Dispose()
    , $stream.ToArray()
}
$ico = New-Object System.IO.MemoryStream
$w = New-Object System.IO.BinaryWriter $ico
$w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]$sizes.Count)
$offset = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
    $s = $sizes[$i] % 256   # 256 is written as 0
    $w.Write([byte]$s); $w.Write([byte]$s); $w.Write([byte]0); $w.Write([byte]0)
    $w.Write([uint16]1); $w.Write([uint16]32)
    $w.Write([uint32]$pngs[$i].Length); $w.Write([uint32]$offset)
    $offset += $pngs[$i].Length
}
foreach ($png in $pngs) { $w.Write($png) }
$w.Flush()
[System.IO.File]::WriteAllBytes((Join-Path $out 'groveshell.ico'), $ico.ToArray())
$logo.Dispose()

Write-Host "Installer assets written to $out"
