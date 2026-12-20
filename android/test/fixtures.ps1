<#
.SYNOPSIS
    Makes six small JPEGs and pushes them to a device, so a fresh emulator has a library to test.

.DESCRIPTION
    The emulator starts empty, and an empty library leaves half the GUI suite with nothing to tap.
    Run this once, then in the app: Open Folder -> Pictures -> lc-fixtures -> USE THIS FOLDER ->
    ALLOW (the AVD keeps the import). See docs/android-gui-testing.md.

.EXAMPLE
    .\fixtures.ps1 -Serial emulator-5554
#>
[CmdletBinding()]
param(
    [string]$Serial = '',
    [string]$Remote = '/sdcard/Pictures/lc-fixtures',
    # Keep the generated JPEGs here too (default: a temporary folder, removed afterwards).
    [string]$Dir = ''
)
$ErrorActionPreference = 'Stop'

$adbCandidates = @()
if ($env:ANDROID_HOME) { $adbCandidates += (Join-Path $env:ANDROID_HOME 'platform-tools/adb.exe') }
$found = Get-Command adb -ErrorAction SilentlyContinue
if ($found) { $adbCandidates += $found.Source }
$adb = $adbCandidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
if (-not $adb) { throw 'adb is not available: set ANDROID_HOME or put platform-tools on PATH' }
$serialArg = @()
if ($Serial) { $serialArg = @('-s', $Serial) }

$temporary = -not $Dir
if ($temporary) { $Dir = Join-Path ([System.IO.Path]::GetTempPath()) ('lc-fixtures-' + (Get-Random)) }
New-Item -ItemType Directory -Force $Dir | Out-Null

Add-Type -AssemblyName System.Drawing
$names = @('gradient-warm.jpg', 'gradient-cool.jpg', 'grid.jpg', 'portrait.jpg', 'sunset.jpg', 'detail.jpg')
for ($i = 0; $i -lt $names.Count; $i++) {
    $bmp = New-Object System.Drawing.Bitmap 1600, 1067
    $graphics = [System.Drawing.Graphics]::FromImage($bmp)
    $from = [System.Drawing.Color]::FromArgb(255, (40 + $i * 30) % 256, (90 + $i * 20) % 256, (160 + $i * 15) % 256)
    $to = [System.Drawing.Color]::FromArgb(255, (200 - $i * 20) % 256, (120 + $i * 10) % 256, 60)
    $brush = [System.Drawing.Drawing2D.LinearGradientBrush]::new(
        [System.Drawing.Point]::new(0, 0), [System.Drawing.Point]::new(1600, 1067), $from, $to)
    $graphics.FillRectangle($brush, 0, 0, 1600, 1067)
    $pen = [System.Drawing.Pen]::new([System.Drawing.Color]::White, 6)
    for ($k = 0; $k -lt 8; $k++) { $graphics.DrawLine($pen, 0, (120 + $k * 120), 1600, (200 + $k * 100)) }
    $font = [System.Drawing.Font]::new('Arial', 72)
    $graphics.DrawString("LC $i", $font, [System.Drawing.Brushes]::White, 60, 60)
    $graphics.Dispose()
    $bmp.Save((Join-Path $Dir $names[$i]), [System.Drawing.Imaging.ImageFormat]::Jpeg)
    $bmp.Dispose()
}

& $adb @serialArg shell mkdir -p $Remote | Out-Null
& $adb @serialArg push (Join-Path $Dir '.') ($Remote + '/') | Out-Null
Write-Output ("pushed " + $names.Count + " photos to " + $Remote)
if ($temporary) { Remove-Item -LiteralPath $Dir -Recurse -Force }
