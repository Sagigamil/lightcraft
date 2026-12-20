<#
.SYNOPSIS
    Times a finger drag on a develop slider and on the curve, from the app's own counters.

.DESCRIPTION
    Diagnostic, not a gate: it drags with the real Android input pipeline and samples `ui.inspect.perf`
    while the finger moves, so a lag is a number (frame, logic, update, loupe render, queue) instead of
    a feeling. Needs a `-Control` build running (`build.ps1 -Control`) and the port forwarded.

.EXAMPLE
    .\drag-probe.ps1 -Serial 192.168.1.110:5555
#>
[CmdletBinding()]
param(
    [string]$Serial = '',
    [int]$Port = 7980,
    [int]$Seconds = 3,
    [string]$OutDir = ''
)
$ErrorActionPreference = 'Stop'

$adb = (Join-Path $env:ANDROID_HOME 'platform-tools/adb.exe')
if (-not $env:ANDROID_HOME -or -not (Test-Path $adb)) { throw 'set ANDROID_HOME to the Android SDK' }
$serialArg = @()
if ($Serial) { $serialArg = @('-s', $Serial) }
if (-not $OutDir) { $OutDir = Join-Path $PSScriptRoot '..\dist\drag-probe' }
New-Item -ItemType Directory -Force $OutDir | Out-Null
$run = Join-Path $OutDir (Get-Date -Format 'yyyyMMdd-HHmmss')
New-Item -ItemType Directory -Force $run | Out-Null

$script:Client = $null
function Connect-Control {
    $c = New-Object System.Net.Sockets.TcpClient
    $c.Connect('127.0.0.1', $Port)
    $script:Client = $c
    $stream = $c.GetStream()
    $stream.ReadTimeout = 30000
    $script:Reader = New-Object System.IO.StreamReader($stream)
    $script:Writer = New-Object System.IO.StreamWriter($stream)
    $script:Writer.AutoFlush = $true
    $script:NextId = 0
}
function Control([string]$method, $params = $null) {
    $script:NextId++
    $body = [ordered]@{ id = $script:NextId; method = $method }
    if ($null -ne $params) { $body['params'] = $params }
    $script:Writer.WriteLine(($body | ConvertTo-Json -Depth 20 -Compress))
    $line = $script:Reader.ReadLine()
    if (-not $line) { throw "control closed on $method" }
    $reply = $line | ConvertFrom-Json
    if (-not $reply.ok) { throw "$method failed: $($reply.error)" }
    return $reply.result
}
function Get-Widget([string]$id) {
    $hits = @(Control 'ui.widgets' @{ filter = $id }) | Where-Object { $_.id -eq $id }
    if (-not $hits) { return $null }
    return $hits[-1]
}
function Sample-Row($perf) {
    return ("fps={0,5} frame={1,6} logic={2,6} update={3,6} loupe={4,6} q={5} inflight={6}" -f `
        [math]::Round([double]$perf.fps, 1), [math]::Round([double]$perf.frameMs, 1), [math]::Round([double]$perf.logicMs, 1), `
        [math]::Round([double]$perf.updateMs, 1), [math]::Round([double]$perf.lastRenderMs, 1), $perf.renderQueue, $perf.rendersInFlight)
}
function Probe([string]$name, [int]$x1, [int]$y1, [int]$x2, [int]$y2) {
    Write-Output ""
    Write-Output ("== " + $name + " ==")
    $rows = @()
    $proc = Start-Process -FilePath $adb -ArgumentList (@($serialArg) + @('shell', 'input', 'swipe', $x1, $y1, $x2, $y2, "$($Seconds * 1000)")) -PassThru -WindowStyle Hidden
    while (-not $proc.HasExited) {
        Start-Sleep -Milliseconds 200
        $row = Sample-Row (Control 'ui.inspect').perf
        $rows += $row
        Write-Output $row
    }
    Start-Sleep -Milliseconds 500
    Write-Output ("after: " + (Sample-Row (Control 'ui.inspect').perf))
    $file = (Join-Path $run ($name -replace '[^a-zA-Z0-9]', '-')) + '.txt'
    $rows | Set-Content -LiteralPath $file
}

& $adb @serialArg forward "tcp:$Port" "tcp:$Port" | Out-Null
Connect-Control
$state = Control 'ui.inspect'
$ppp = [double]$state.pixelsPerPoint
Write-Output ("device: " + $Serial + "  window " + ($state.window -join 'x') + "  gpu=" + $state.perf.gpu + "  windowDevice=" + $state.perf.gpuWindowDevice + "  screenTextures=" + $state.perf.screenTextures + "  mainOnGpu=" + $state.perf.mainOnGpu)
Write-Output ("idle: " + (Sample-Row $state.perf))

Control 'ui.set' @{ view = 'detail'; right = 'edit'; openSections = @('light') } | Out-Null
Start-Sleep -Milliseconds 1200
$r = Get-Widget 'slider:light.exposure'
if ($r) {
    $x1 = [int](([double]$r.rect[0] + [double]$r.rect[2] * 0.4) * $ppp)
    $x2 = [int](([double]$r.rect[0] + [double]$r.rect[2] * 0.85) * $ppp)
    $y = [int](([double]$r.rect[1] + [double]$r.rect[3] * 0.5) * $ppp)
    Probe 'slider-exposure' $x1 $y $x2 $y
}
# the curve lives in its own panel section: open the Tools flyout for it, then drag the graph
Control 'ui.set' @{ view = 'detail'; right = 'edit'; openSections = @('light', 'curve') } | Out-Null
Start-Sleep -Milliseconds 800
$c = Get-Widget 'curve:inputHistogram'
if ($c) {
    $x1 = [int](([double]$c.rect[0] + [double]$c.rect[2] * 0.45) * $ppp)
    $x2 = [int](([double]$c.rect[0] + [double]$c.rect[2] * 0.6) * $ppp)
    $y1 = [int](([double]$c.rect[1] + [double]$c.rect[3] * 0.2) * $ppp)
    $y2 = [int](([double]$c.rect[1] + [double]$c.rect[3] * 0.8) * $ppp)
    Probe 'curve' $x1 $y1 $x2 $y2
}
Write-Output ""
Write-Output ("artefacts: " + $run)
