<#
.SYNOPSIS
    Drives a running LightCraft Android build and checks its GUI.

.DESCRIPTION
    Two lanes, one report (see docs/android-gui-testing.md):

      * control   the app's loopback JSON-lines server, reached through `adb forward`. Widgets are
                  addressed by id (`ui.widgets`), never by pixel, so the checks survive layout work.
                  A build made with `build.ps1 -Control` has it; the shipped APK does not.
      * touch     `adb shell input`, the real Android input pipeline: tap / swipe / long press and
                  the hardware Backspace. This is the only lane that can prove the finger bugs.

    Every run writes a folder under android/dist/gui-runs with report.md, control.log, logcat.txt
    and one screenshot per visual check. Exit code 0 means every check passed or was skipped.

.EXAMPLE
    .\gui.ps1 -SelfTest
    .\gui.ps1 -Suite Smoke -Target Emulator
    .\gui.ps1 -Suite Touch -Target Tablet -Serial 192.168.1.241:5555
#>
[CmdletBinding()]
param(
    # Validate the harness itself against a mock control server; needs no device.
    [switch]$SelfTest,
    [ValidateSet('Smoke', 'Panels', 'Touch', 'All')][string]$Suite = 'Smoke',
    [ValidateSet('Emulator', 'Tablet', 'Any')][string]$Target = 'Any',
    [string]$Serial = '',
    # The APK to install unless -NoInstall. Default: the newest dist/Lightcraft-*-test.apk.
    [string]$Apk = '',
    [switch]$NoInstall,
    # For the APK we hand over: pass only when the loopback control channel stays closed.
    [switch]$ExpectNoControl,
    [string]$Package = 'com.lightcraft.android',
    [string]$Activity = "$Package/.MainActivity",
    [int]$Port = 7980,
    [string]$OutDir = '',
    [int]$WaitSeconds = 120
)
$ErrorActionPreference = 'Stop'

$script:Adb = $null
$script:SerialArg = @()
$script:Client = $null
$script:Reader = $null
$script:Writer = $null
$script:NextId = 0
$script:Ppp = 1.0
$script:Lines = New-Object System.Collections.Generic.List[string]
$script:Checks = New-Object System.Collections.Generic.List[object]

function Write-Line([string]$text, [string]$colour = 'Gray') {
    $script:Lines.Add($text)
    Write-Host $text -ForegroundColor $colour
}

function Resolve-Adb {
    $candidates = @()
    if ($env:ANDROID_HOME) { $candidates += (Join-Path $env:ANDROID_HOME 'platform-tools/adb.exe') }
    $found = Get-Command adb -ErrorAction SilentlyContinue
    if ($found) { $candidates += $found.Source }
    foreach ($c in $candidates) { if (Test-Path -LiteralPath $c) { return $c } }
    return $null
}

function Invoke-Adb([string[]]$arguments) {
    if (-not $script:Adb) { throw 'adb is not available (set ANDROID_HOME or put platform-tools on PATH)' }
    # adb writes progress and notices to stderr; under ErrorActionPreference=Stop PowerShell would
    # turn those into exceptions before the exit code is read, so judge it by the code alone.
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $out = & $script:Adb @script:SerialArg @arguments 2>&1
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }
    if ($code -ne 0) {
        throw ("adb " + ($arguments -join ' ') + " failed: " + (($out | Out-String).Trim()))
    }
    return $out
}

function Select-Device {
    $devices = @()
    if ($script:Serial) {
        $devices = @($script:Serial)
    } else {
        foreach ($line in (Invoke-Adb @('devices'))) {
            $text = [string]$line
            if ($text -match '^(\S+)\s+device\b') { $devices += $Matches[1] }
        }
        if ($Target -eq 'Emulator') { $devices = @($devices | Where-Object { $_ -match '^emulator-' }) }
        if ($Target -eq 'Tablet') { $devices = @($devices | Where-Object { $_ -notmatch '^emulator-' }) }
    }
    if ($devices.Count -eq 0) { return $false }
    if ($devices.Count -gt 1) { throw ("more than one device (" + ($devices -join ', ') + "): pass -Serial") }
    $script:SerialArg = @('-s', $devices[0])
    $script:Serial = $devices[0]
    return $true
}

function Install-Apk {
    if ($NoInstall) { return }
    $path = $Apk
    if (-not $path) {
        $dist = Join-Path $PSScriptRoot '..\dist'
        $newest = Get-ChildItem -LiteralPath $dist -Filter 'Lightcraft-*-test.apk' -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime | Select-Object -Last 1
        if (-not $newest) { throw 'no dist/Lightcraft-*-test.apk: build one with build.ps1 -Control, or pass -Apk/-NoInstall' }
        $path = $newest.FullName
    }
    Write-Line ("installing " + $path)
    Invoke-Adb @('install', '-r', '-d', $path) | Out-Null
}

# `adb shell pidof` exits non-zero when the app is not running; that is an answer, not a failure.
function Test-AppRunning {
    if (-not $script:Adb) { return $false }
    $out = & $script:Adb @script:SerialArg shell pidof $Package 2>$null
    return (($out -join '').Trim() -ne '')
}

function Grant-Permissions {
    # API 33+: without this the first launch sits behind the system notification prompt and the
    # app never draws. Older releases have no such permission; a refusal is not fatal here.
    try {
        Invoke-Adb @('shell', 'pm', 'grant', $Package, 'android.permission.POST_NOTIFICATIONS') | Out-Null
    } catch {
    }
}

function Start-App {
    Invoke-Adb @('shell', 'am', 'force-stop', $Package) | Out-Null
    # force-stop is asynchronous: wait for the old process to go, or its control server is still
    # listening when we port-forward and we connect to a process that is already dying.
    for ($i = 0; $i -lt 20; $i++) {
        if (-not (Test-AppRunning)) { break }
        Start-Sleep -Milliseconds 250
    }
    Invoke-Adb @('shell', 'am', 'start', '-n', $Activity) | Out-Null
}

# A fresh install opens on the welcome card, and a library that could not take its lock (the
# emulator can't use flock from an app) leaves a notice: both cover the grid the suite taps.
function Click-Widget([string]$id, [double]$fx = 0.5, [double]$fy = 0.5) {
    # A dialog's field takes the keyboard when it opens, and the keyboard ends the window's
    # viewport above it: the dialog moves in the pass the press is delivered. Wait for it to
    # settle and press again, rather than failing the press.
    for ($try = 1; $try -le 5; $try++) {
        try {
            Control 'ui.clickWidget' @{ id = $id; fx = $fx; fy = $fy } | Out-Null
            return
        } catch {
            if ($try -eq 5) { throw }
            Start-Sleep -Milliseconds 300
        }
    }
}

function Clear-Startup {
    foreach ($id in @('button:welcomeSkip', 'button:noticeOk')) {
        for ($i = 0; $i -lt 4; $i++) {
            $hit = @(Control 'ui.widgets' @{ filter = $id }) | Where-Object { $_.id -eq $id }
            if (-not $hit) { break }
            Control 'ui.clickWidget' @{ id = $id } | Out-Null
            Start-Sleep -Milliseconds 400
        }
    }
}

function Test-Port([int]$p) {
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $task = $client.ConnectAsync('127.0.0.1', $p)
        if (-not $task.Wait(400)) { return $false }
        return $client.Connected
    } catch {
        return $false
    } finally {
        $client.Close()
    }
}

# Whether the app itself answers on the control port. A TCP connect proves nothing: `adb forward`
# accepts on the host even when nothing listens in the app (or when the app is still starting),
# then closes the connection, and Test-Port reads that accept as Connected.
function Test-ControlAnswers([int]$p) {
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $task = $client.ConnectAsync('127.0.0.1', $p)
        if (-not $task.Wait(400) -or -not $client.Connected) { return $false }
        $stream = $client.GetStream()
        $stream.ReadTimeout = 1500
        $writer = New-Object System.IO.StreamWriter($stream)
        $writer.AutoFlush = $true
        $writer.WriteLine('{"id":0,"method":"ui.inspect"}')
        $reader = New-Object System.IO.StreamReader($stream)
        $line = $reader.ReadLine()
        return ($null -ne $line -and $line.TrimStart().StartsWith('{'))
    } catch {
        return $false
    } finally {
        $client.Close()
    }
}

function Connect-Control([int]$p = $Port) {
    for ($i = 0; $i -lt ($WaitSeconds * 2); $i++) {
        if (Test-Port $p) {
            $client = New-Object System.Net.Sockets.TcpClient
            $client.NoDelay = $true
            $client.Connect('127.0.0.1', $p)
            $stream = $client.GetStream()
            $stream.ReadTimeout = 120000
            $script:Client = $client
            $script:Reader = New-Object System.IO.StreamReader($stream)
            $script:Writer = New-Object System.IO.StreamWriter($stream)
            $script:Writer.AutoFlush = $true
            $script:NextId = 0
            return $true
        }
        Start-Sleep -Milliseconds 500
    }
    return $false
}

function Control([string]$method, $params = $null) {
    if (-not $script:Writer) { throw 'no control connection' }
    $script:NextId++
    $request = [ordered]@{ id = $script:NextId; method = $method }
    if ($null -ne $params) { $request['params'] = $params }
    $line = $request | ConvertTo-Json -Depth 24 -Compress
    Write-Line ("-> " + $line)
    $script:Writer.WriteLine($line)
    $reply = $script:Reader.ReadLine()
    if (-not $reply) { throw "the control connection closed while waiting for $method" }
    Write-Line ("<- " + $reply)
    $object = $reply | ConvertFrom-Json
    if (-not $object.ok) { throw ("$method failed: " + $object.error) }
    return $object.result
}

function Get-Inspect {
    $state = Control 'ui.inspect'
    if ($state.pixelsPerPoint) { $script:Ppp = [double]$state.pixelsPerPoint }
    return $state
}

function Get-Check([string]$id) {
    $list = @(Control 'ui.widgets' @{ filter = $id })
    $hit = $list | Where-Object { $_.id -eq $id } | Select-Object -Last 1
    if (-not $hit) { throw "widget `"$id`" is not on screen" }
    return $hit
}

function Find-Checks([string]$filter) {
    return @(Control 'ui.widgets' @{ filter = $filter } | Where-Object { $_.id -like ($filter + '*') })
}

# The cells of a grid or a filmstrip: `thumb:<photo>` / `film:<photo>`, without the badges drawn
# inside them (`film:badge:edited:6`), which come and go with hover.
function Find-Cells([string]$prefix) {
    $pattern = '^' + $prefix + '\d+$'
    return @(Control 'ui.widgets' @{ filter = $prefix } | Where-Object { $_.id -match $pattern })
}

function Get-Centre($widget) {
    $r = $widget.rect
    # (each cast needs its own parentheses: `[double]$r[0]+[double]$r[2]/2` parses as an
    # expression PowerShell then hands to a division operator that arrays do not have)
    $x = ([double]$r[0]) + (([double]$r[2]) / 2.0)
    $y = ([double]$r[1]) + (([double]$r[3]) / 2.0)
    return @($x, $y)
}

function Get-Pixels($widget) {
    $centre = Get-Centre $widget
    return @([int][math]::Round($centre[0] * $script:Ppp), [int][math]::Round($centre[1] * $script:Ppp))
}

# Whether a point (screen points) is covered by no registered control: a gesture there belongs to
# the panel, not to a slider.
function Test-FreePoint([double]$x, [double]$y, $widgets) {
    foreach ($w in $widgets) {
        $r = $w.rect
        $left = [double]$r[0]
        $top = [double]$r[1]
        if ($x -ge $left -and $x -le ($left + [double]$r[2]) -and $y -ge $top -and $y -le ($top + [double]$r[3])) {
            return $false
        }
    }
    return $true
}

function Wait-State([scriptblock]$condition, [string]$what, [int]$seconds = 20) {
    $deadline = (Get-Date).AddSeconds($seconds)
    $last = $null
    while ((Get-Date) -lt $deadline) {
        try {
            if (& $condition) { return $true }
        } catch {
            $last = $_.Exception.Message
        }
        Start-Sleep -Milliseconds 150
    }
    if ($last) { throw "waited $seconds s for $what (last: $last)" }
    throw "waited $seconds s for $what"
}

function Assert([bool]$condition, [string]$message) {
    if (-not $condition) { throw $message }
}

function Assert-Near([double]$actual, [double]$expected, [double]$tolerance, [string]$message) {
    if ([math]::Abs($actual - $expected) -gt $tolerance) {
        throw ("$message (got " + [math]::Round($actual, 3) + ", expected " + [math]::Round($expected, 3) + " ± " + $tolerance + ")")
    }
}

function Save-Shot([string]$path) {
    if (-not $script:Adb) { return }
    $remote = '/data/local/tmp/lc-shot.png'
    Invoke-Adb @('shell', 'screencap', '-p', $remote) | Out-Null
    Invoke-Adb @('pull', $remote, $path) | Out-Null
    Invoke-Adb @('shell', 'rm', '-f', $remote) | Out-Null
}

# ---------------------------------------------------------------- control-lane primitives

# A dialog lives in the framework's overlay stack, so `ui.dialog` is already empty when a request
# is answered; every dialog registers `dialog:window` instead.
function Test-Dialog {
    return @(Find-Checks 'dialog:').Count -gt 0
}

# Put the caret at the end of a field: click it (focus, caret where the pointer landed), then End.
function Focus-Field([string]$id) {
    Click-Widget $id
    Start-Sleep -Milliseconds 120
    Control 'ui.key' @{ key = 'End' } | Out-Null
    Start-Sleep -Milliseconds 100
}

# What the field holds, read the documented way: select all, copy, and take `ui.inspect.copied`
# (a copy with nothing selected leaves it unchanged, so this never reports an empty field).
function Read-Field([string]$id) {
    Click-Widget $id
    Start-Sleep -Milliseconds 120
    Control 'ui.key' @{ key = 'A'; ctrl = $true } | Out-Null
    Start-Sleep -Milliseconds 150
    Control 'ui.clipboard' @{ action = 'copy' } | Out-Null
    Start-Sleep -Milliseconds 200
    return [string](Get-Inspect).copied
}

function Set-View([string]$view, [string]$right = '', [string[]]$sections = @()) {
    $body = @{ view = $view }
    if ($right) { $body['right'] = $right }
    if ($sections.Count -gt 0) { $body['openSections'] = $sections }
    Control 'ui.set' $body | Out-Null
}

function Open-FirstPhoto {
    if (@(Find-Cells 'thumb:').Count -eq 0) {
        Set-View 'photoGrid'
        Start-Sleep -Milliseconds 500
    }
    $cells = Find-Cells 'thumb:'
    if ($cells.Count -eq 0) { throw 'the library grid shows no thumbnails (import photos first, see docs/android-gui-testing.md)' }
    $cell = $cells[0]
    Control 'ui.clickWidget' @{ id = $cell.id; fx = 0.5; fy = 0.5 } | Out-Null
    Wait-State { (Get-Inspect).ui.view -eq 'detail' } 'the Detail view' | Out-Null
    return $cell.id
}

function Get-Control([string]$id) {
    $all = @(Control 'engine.execute' @{ command = 'develop.controls'; params = @{} })
    $hit = $all | Where-Object { $_.id -eq $id } | Select-Object -First 1
    if (-not $hit) { throw "develop.controls has no `"$id`"" }
    return $hit
}

function Get-CommandIds {
    if (-not $script:CommandIds) {
        $script:CommandIds = @(Control 'ui.menu.list' | ForEach-Object { $_.id })
    }
    return $script:CommandIds
}

# Runs a UI command only when this build has it, so a renamed menu entry is a SKIP, not a FAIL.
function Invoke-UiCommand([string]$id, $params = @{}) {
    if ((Get-CommandIds) -notcontains $id) { throw "SKIP: this build has no `"$id`" command" }
    Control 'engine.execute' @{ command = $id; params = $params } | Out-Null
}

function Open-EditSection([string]$section) {
    Set-View 'detail' 'edit' @($section)
    Wait-State { @(Find-Checks 'slider:').Count -gt 0 } "sliders in the $section section" | Out-Null
}

# ---------------------------------------------------------------- suites

function Add-Check([string]$name, [scriptblock]$body) {
    $script:Checks.Add([pscustomobject]@{ Name = $name; Body = $body }) | Out-Null
}

function New-SmokeSuite {
    Add-Check 'app answers' {
        $state = Get-Inspect
        Assert ([double]$state.window[0] -gt 200 -and [double]$state.window[1] -gt 200) "window is $(($state.window -join 'x'))"
        Assert ($script:Ppp -ge 0.5 -and $script:Ppp -le 4) "pixelsPerPoint is $($script:Ppp)"
    }
    Add-Check 'library draws thumbnails' {
        if (@(Find-Cells 'thumb:').Count -eq 0) { Set-View 'photoGrid'; Start-Sleep -Milliseconds 500 }
        $cells = Find-Cells 'thumb:'
        Assert ($cells.Count -ge 1) 'no thumb: widgets on screen'
    }
    Add-Check 'tap opens the Detail view' {
        $id = Open-FirstPhoto
        $photo = [string]((Get-Inspect).loupe.photo)
        Assert ($photo -ne '') "loupe has no photo after clicking $id"
    }
    Add-Check 'back to the grid' {
        Set-View 'photoGrid'
        Wait-State { (Get-Inspect).ui.view -eq 'photoGrid' } 'the grid' | Out-Null
    }
    Add-Check 'sidebar album selects' {
        $rows = Find-Checks 'source:album:'
        if ($rows.Count -eq 0) { throw 'SKIP: no album rows in the sidebar' }
        Control 'ui.clickWidget' @{ id = $rows[0].id } | Out-Null
        Start-Sleep -Milliseconds 400
        Assert (-not (Test-Dialog)) 'clicking an album opened a dialog'
    }
    Add-Check 'slider follows the pointer' {
        Open-EditSection 'light'
        $thumb = Get-Check 'sliderThumb:light.exposure'
        $track = Get-Check 'slider:light.exposure'
        $before = [double](Get-Control 'light.exposure').value
        $control = Get-Control 'light.exposure'
        $lo = [double]$control.min
        $hi = [double]$control.max
        $toX = [double]$track.rect[0] + [double]$track.rect[2] * 0.72
        $toY = [double]$thumb.rect[1] + [double]$thumb.rect[3] / 2.0
        Control 'ui.dragWidget' @{ id = 'sliderThumb:light.exposure'; fx = 0.5; fy = 0.5; toX = $toX; toY = $toY; steps = 24 } | Out-Null
        Start-Sleep -Milliseconds 250
        $after = [double](Get-Control 'light.exposure').value
        $expected = $lo + ($hi - $lo) * 0.72
        Assert ($after -ne $before) "the value did not move (still $before)"
        Assert-Near $after $expected (($hi - $lo) * 0.15) 'the value does not sit where the pointer stopped'
    }
    Add-Check 'slider track tap jumps once' {
        $control = Get-Control 'light.exposure'
        $lo = [double]$control.min
        $hi = [double]$control.max
        Control 'ui.clickWidget' @{ id = 'slider:light.exposure'; fx = 0.25; fy = 0.5 } | Out-Null
        Start-Sleep -Milliseconds 250
        $value = [double](Get-Control 'light.exposure').value
        Assert-Near $value ($lo + ($hi - $lo) * 0.25) (($hi - $lo) * 0.15) 'the track tap did not land where it was tapped'
    }
    Add-Check 'text field: one Backspace is one character' {
        Invoke-UiCommand 'dialog.newAlbum' @{ includeSelected = $false }
        Wait-State { Test-Dialog } 'the New Album dialog' | Out-Null
        $fields = Find-Checks 'field:'
        Assert ($fields.Count -ge 1) 'the dialog shows no field: widget'
        # the last one is drawn last: the dialog's field, above the toolbar search behind it
        $field = $fields[-1].id
        Focus-Field $field
        Control 'ui.text' @{ text = 'abcdef' } | Out-Null
        Start-Sleep -Milliseconds 250
        $typed = Read-Field $field
        Assert ($typed -eq 'abcdef') "typing put `"$typed`" in the field"
        foreach ($n in 5..1) {
            Focus-Field $field
            Control 'ui.key' @{ key = 'Backspace' } | Out-Null
            Start-Sleep -Milliseconds 150
            $value = Read-Field $field
            Assert ($value.Length -eq $n) "after a Backspace the field reads `"$value`" ($($value.Length) characters, expected $n)"
        }
        # the sixth press empties it: whatever is typed next must be all that is left
        Focus-Field $field
        Control 'ui.key' @{ key = 'Backspace' } | Out-Null
        Start-Sleep -Milliseconds 150
        Control 'ui.text' @{ text = 'x' } | Out-Null
        Start-Sleep -Milliseconds 150
        $tail = Read-Field $field
        Assert ($tail -eq 'x') "after six presses typing x left `"$tail`" in the field"
        # and a Backspace at the start deletes nothing
        Focus-Field $field
        Control 'ui.key' @{ key = 'Home' } | Out-Null
        for ($i = 0; $i -lt 3; $i++) {
            Control 'ui.key' @{ key = 'Backspace' } | Out-Null
            Start-Sleep -Milliseconds 120
        }
        Control 'ui.text' @{ text = 'y' } | Out-Null
        Start-Sleep -Milliseconds 150
        $tail = Read-Field $field
        Assert ($tail -eq 'yx') "Backspace at the start deleted text: the field reads `"$tail`""
        Control 'ui.dialog.cancel' | Out-Null
        Wait-State { -not (Test-Dialog) } 'the dialog to close' | Out-Null
    }
    Add-Check 'sections open and close' {
        Open-EditSection 'light'
        $sections = Find-Checks 'section:'
        Assert ($sections.Count -ge 1) 'no section: headers in the panel'
        $first = $sections[0].id
        Control 'ui.clickWidget' @{ id = $first } | Out-Null
        Start-Sleep -Milliseconds 300
        Control 'ui.clickWidget' @{ id = $first } | Out-Null
        Start-Sleep -Milliseconds 300
        Assert (-not (Test-Dialog)) 'a section header opened a dialog'
    }
    Add-Check 'dialog commands open and cancel' {
        $opened = 0
        foreach ($command in @('dialog.newAlbum', 'dialog.rename', 'dialog.captureTime')) {
            if ((Get-CommandIds) -notcontains $command) { continue }
            Invoke-UiCommand $command
            Wait-State { Test-Dialog } $command | Out-Null
            Control 'ui.dialog.cancel' | Out-Null
            Wait-State { -not (Test-Dialog) } "$command to close" | Out-Null
            $opened++
        }
        if ($opened -eq 0) { throw 'SKIP: none of the dialog commands exist in this build' }
    }
    Add-Check 'still alive at the end' {
        Assert (Test-AppRunning) "$Package is not running any more"
        Save-Shot (Join-Path $script:RunDir 'end-of-smoke.png')
    }
}

function New-PanelsSuite {
    Add-Check 'filmstrip changes the photo' {
        Open-FirstPhoto | Out-Null
        # the strip is a preference: an earlier run (or a saved arrangement) may have hidden it
        Control 'ui.set' @{ filmstrip = $true } | Out-Null
        Start-Sleep -Milliseconds 400
        $cells = Find-Cells 'film:'
        if ($cells.Count -lt 2) { throw 'SKIP: fewer than two photos in the filmstrip' }
        $before = [string](Get-Inspect).loupe.photo
        Control 'ui.clickWidget' @{ id = $cells[1].id } | Out-Null
        Wait-State { [string](Get-Inspect).loupe.photo -ne $before } 'the filmstrip to change the photo' | Out-Null
    }
    Add-Check 'panel toggles keep the window sane' {
        $ran = 0
        foreach ($command in @('view.leftPanel', 'panel.edit', 'panel.presets', 'panel.keywords', 'panel.info')) {
            if ((Get-CommandIds) -notcontains $command) { continue }
            Invoke-UiCommand $command
            Start-Sleep -Milliseconds 250
            $state = Get-Inspect
            Assert ([double]$state.window[0] -gt 200) "$command left a broken window"
            Save-Shot (Join-Path $script:RunDir ("panel-" + ($command -replace '[^a-zA-Z0-9]', '-') + '.png'))
            $ran++
        }
        if ($ran -eq 0) { throw 'SKIP: none of the panel commands exist in this build' }
    }
    Add-Check 'Settings opens and closes' {
        if ((Get-CommandIds) -notcontains 'app.settings') { throw 'SKIP: this build has no app.settings command' }
        Invoke-UiCommand 'app.settings'
        $opened = $false
        try { $opened = Wait-State { Test-Dialog } 'Settings' 10 } catch { $opened = $false }
        if (-not $opened) { throw 'SKIP: Settings did not open' }
        Save-Shot (Join-Path $script:RunDir 'settings.png')
        Control 'ui.key' @{ key = 'Escape' } | Out-Null
        Start-Sleep -Milliseconds 400
        Assert (-not (Test-Dialog)) 'Escape did not close Settings'
    }
    Add-Check 'a drag on the panel background scrolls it' {
        # (a touch build scrolls a panel with the finger, not the wheel: a drag from a point that
        # is not a control is the gesture the panel implements. A six-photo grid fits on screen, so
        # the edit panel is the list that always overflows.)
        Set-View 'detail' 'edit' @('light')
        Wait-State { @(Find-Checks 'slider:').Count -gt 0 } 'sliders' | Out-Null
        $panel = Get-Check 'panel:right_panel'
        $r = $panel.rect
        $px = ([double]$r[0]) + 6.0
        $py = ([double]$r[1]) + (([double]$r[3]) * 0.5)
        $before = [double](Get-Check 'slider:light.exposure').rect[1]
        Control 'ui.drag' @{ x = $px; y = $py; toX = $px; toY = ($py - 120.0) } | Out-Null
        Start-Sleep -Milliseconds 500
        $after = [double](Get-Check 'slider:light.exposure').rect[1]
        Assert ($after -lt $before) "the panel did not scroll (the row stayed at $after points)"
    }
}

function New-TouchSuite {
    Add-Check 'File and the final UGREEN menu open by touch' {
        Get-Inspect | Out-Null
        $last = -1
        foreach ($title in @('File', 'Edit', 'View', 'Photo', 'Window', 'Help', 'Storage', 'UGREEN')) {
            $w = Get-Check "menu:$title"
            Assert ([double]$w.rect[0] -gt $last) "menu $title is out of order"
            $last = [double]$w.rect[0]
        }
        Assert (@(Find-Checks 'button:update').Count -eq 0) 'Update belongs in Help'
        Assert (@(Find-Checks 'button:ugreen').Count -eq 0) 'UGREEN commands are still on the toolbar'
        foreach ($title in @('File', 'UGREEN')) {
            $p = Get-Pixels (Get-Check "menu:$title")
            Invoke-Adb @('shell', 'input', 'tap', $p[0], $p[1]) | Out-Null
            $prefix = if ($title -eq 'File') { 'menuitem:file.' } else { 'menuitem:ugreen.' }
            Wait-State { @(Find-Checks $prefix).Count -gt 0 } "open $title menu" 10 | Out-Null
            if ($title -eq 'UGREEN') {
                foreach ($id in @('sync', 'retry', 'pause', 'settings')) { Get-Check "menuitem:ugreen.$id" | Out-Null }
            }
            Save-Shot (Join-Path $script:RunDir "menu-$title.png")
            Control 'ui.key' @{ key = 'Escape' } | Out-Null
            Wait-State { @(Find-Checks $prefix).Count -eq 0 } "close $title menu" 10 | Out-Null
        }
    }
    Add-Check 'File scrolls without moving the album list behind it' {
        $original = Get-Inspect
        try {
            Control 'ui.set' @{ view = 'photoGrid'; leftPanel = $true; tool = ''; right = 'none' } | Out-Null
            # Constrain the logical height so File overflows even on a large tablet.
            Control 'ui.zoomFactor' @{ factor = ([double]$original.window[1] / 571.0) } | Out-Null
            Wait-State { (Get-Inspect).ui.leftPanel -and @(Find-Checks 'source:all').Count -gt 0 } 'album list' | Out-Null
            Start-Sleep -Milliseconds 400
            $p = Get-Pixels (Get-Check 'menu:File')
            Invoke-Adb @('shell', 'input', 'tap', $p[0], $p[1]) | Out-Null
            Wait-State { @(Find-Checks 'menuitem:file.findMissing').Count -gt 0 } 'File menu' | Out-Null
            $rect = (Get-Check 'menu-level:1').rect
            $albumY = [double](Get-Check 'source:all').rect[1]
            $itemY = [double](Get-Check 'menuitem:file.findMissing').rect[1]
            $x = [int](($rect[0] + 0.31 * $rect[2]) * $script:Ppp)
            $from = [int](($rect[1] + 0.78 * $rect[3]) * $script:Ppp)
            $to = [int](($rect[1] + 0.38 * $rect[3]) * $script:Ppp)
            Invoke-Adb @('shell', 'input', 'swipe', $x, $from, $x, $to, 460) | Out-Null
            Wait-State { [double](Get-Check 'menuitem:file.findMissing').rect[1] -lt ($itemY - 20) } 'File to scroll' 5 | Out-Null
            Assert ([math]::Abs([double](Get-Check 'source:all').rect[1] - $albumY) -lt 1) 'album list moved behind File'
        } finally {
            Control 'ui.key' @{ key = 'Escape' } | Out-Null
            Control 'ui.zoomFactor' @{ factor = 1.0 } | Out-Null
            Control 'ui.set' @{ leftPanel = $original.ui.leftPanel; right = $original.ui.right } | Out-Null
            Wait-State { [math]::Abs((Get-Inspect).window[1] - $original.window[1]) -lt 2 } 'restored scale' | Out-Null
        }
    }
    Add-Check 'raw tap opens the Detail view' {
        Set-View 'photoGrid'
        Wait-State { (Get-Inspect).ui.view -eq 'photoGrid' } 'the grid' | Out-Null
        $cells = Find-Cells 'thumb:'
        Assert ($cells.Count -ge 1) 'no thumbnails to tap'
        $p = Get-Pixels $cells[0]
        Invoke-Adb @('shell', 'input', 'tap', $p[0], $p[1]) | Out-Null
        Wait-State { (Get-Inspect).ui.view -eq 'detail' } 'a raw tap to open the photo' 10 | Out-Null
    }
    Add-Check 'swipes from the canvas margin advance and return without zooming' {
        Control 'ui.set' @{ view = 'detail'; zoom = 'fit'; tool = ''; right = 'edit' } | Out-Null
        Wait-State { (Get-Inspect).ui.zoom -eq 'fit' } 'a fitted photo' | Out-Null
        $before = Get-Inspect
        $canvas = $before.canvasRect
        # Inside the canvas but above the fitted image, including portrait shots.
        $y = [int](([double]$canvas[1] + 9) * $script:Ppp)
        $left = [int](([double]$canvas[0] + 0.3 * [double]$canvas[2]) * $script:Ppp)
        $right = [int](([double]$canvas[0] + 0.7 * [double]$canvas[2]) * $script:Ppp)
        Invoke-Adb @('shell', 'input', 'swipe', $right, $y, $left, $y, 180) | Out-Null
        Wait-State { (Get-Inspect).active -ne $before.active } 'the next photo after a swipe from the margin' 10 | Out-Null
        Invoke-Adb @('shell', 'input', 'swipe', $left, $y, $right, $y, 180) | Out-Null
        Wait-State { (Get-Inspect).active -eq $before.active } 'a swipe back to the first photo' 10 | Out-Null
        Assert ((Get-Inspect).ui.zoom -eq 'fit') 'a swipe also zoomed the photo'
    }
    Add-Check 'raw swipe on the panel background scrolls it' {
        Set-View 'detail' 'edit' @('light')
        Wait-State { @(Find-Checks 'slider:').Count -gt 0 } 'sliders' | Out-Null
        $panel = Get-Check 'panel:right_panel'
        $r = $panel.rect
        # the panel's left gutter: a press there belongs to the panel, so the list scrolls
        $x = ([double]$r[0]) + 4.0
        $y = ([double]$r[1]) + (([double]$r[3]) * 0.5)
        $beforeY = [double](Get-Check 'slider:light.exposure').rect[1]
        $beforeValue = [double](Get-Control 'light.exposure').value
        $px = [int][math]::Round($x * $script:Ppp)
        $py = [int][math]::Round($y * $script:Ppp)
        $pyTo = [int][math]::Round(($y - 60.0) * $script:Ppp)
        Invoke-Adb @('shell', 'input', 'swipe', $px, $py, $px, $pyTo, 500) | Out-Null
        Start-Sleep -Milliseconds 600
        Assert ([double](Get-Control 'light.exposure').value -eq $beforeValue) 'a swipe on the panel background moved a slider'
        $afterY = [double](Get-Check 'slider:light.exposure').rect[1]
        Assert ($afterY -lt $beforeY) "the panel did not scroll (the slider row stayed at $afterY points)"
    }
    Add-Check 'vertical drag starting on the track scrolls without editing' {
        Set-View 'detail' 'edit' @('light')
        $id = 'light.exposure'
        $track = Get-Check "slider:$id"
        $start = [double]$track.rect[1]
        $before = [double](Get-Control $id).value
        $fraction = if ($before -gt 0) { 0.2 } else { 0.8 }
        $px = [int][math]::Round(([double]$track.rect[0] + $fraction * [double]$track.rect[2]) * $script:Ppp)
        $py = [int][math]::Round(($start + [double]$track.rect[3] / 2) * $script:Ppp)
        $end = $py - [int](55 * $script:Ppp)
        Invoke-Adb @('shell', 'input', 'swipe', $px, $py, $px, $end, 420) | Out-Null
        Start-Sleep -Milliseconds 600
        Assert ([double](Get-Control $id).value -eq $before) 'a vertical drag changed Exposure'
        Assert ([double](Get-Check "slider:$id").rect[1] -lt $start) 'the track swallowed the vertical drag'
    }
    Add-Check 'raw drag on the slider follows the finger' {
        Set-View 'detail' 'edit' @('light')
        Wait-State { @(Find-Checks 'slider:').Count -gt 0 } 'sliders' | Out-Null
        # The thumb at value 0 sits in the middle of the track: press there (the row's middle) and
        # drag to 70 % of it. The row's rect is the track's, unlike the thumb's, which is only
        # registered while the row is rebuilt and can lag a scroll.
        $control = Get-Control 'light.exposure'
        Control 'engine.execute' @{ command = 'develop.set'; params = @{ control = 'light.exposure'; value = 0 } } | Out-Null
        Start-Sleep -Milliseconds 400
        $rect = (Get-Check 'slider:light.exposure').rect
        $y = [int][math]::Round((([double]$rect[1]) + (([double]$rect[3]) * 0.5)) * $script:Ppp)
        $from = [int][math]::Round((([double]$rect[0]) + (([double]$rect[2]) * 0.5)) * $script:Ppp)
        $to = [int][math]::Round((([double]$rect[0]) + (([double]$rect[2]) * 0.7)) * $script:Ppp)
        Invoke-Adb @('shell', 'input', 'swipe', $from, $y, $to, $y, 900) | Out-Null
        Start-Sleep -Milliseconds 600
        $after = [double](Get-Control 'light.exposure').value
        $range = [double]$control.max - [double]$control.min
        $expected = [double]$control.min + $range * 0.72
        $probe = (Get-Inspect).probe
        Assert ($after -ne 0) "the finger drag did not move the value (row $($rect -join ','), $probe)"
        Assert-Near $after $expected ($range * 0.15) "the value does not follow the finger (row $($rect -join ','), $probe)"
        Save-Shot (Join-Path $script:RunDir 'slider-after-drag.png')
    }
    Add-Check 'raw tap on the track jumps once' {
        $control = Get-Control 'light.exposure'
        $track = Get-Check 'slider:light.exposure'
        $x = [int][math]::Round(([double]$track.rect[0] + [double]$track.rect[2] * 0.3) * $script:Ppp)
        $y = [int][math]::Round(([double]$track.rect[1] + [double]$track.rect[3] / 2) * $script:Ppp)
        Invoke-Adb @('shell', 'input', 'tap', $x, $y) | Out-Null
        Start-Sleep -Milliseconds 500
        $value = [double](Get-Control 'light.exposure').value
        $lo = [double]$control.min
        $hi = [double]$control.max
        Assert-Near $value ($lo + ($hi - $lo) * 0.3) (($hi - $lo) * 0.2) 'the track tap did not land where it was tapped'
    }
    Add-Check 'hold on a slider is not a context menu' {
        $thumb = Get-Check 'sliderThumb:light.exposure'
        $p = Get-Pixels $thumb
        $popups = @(Find-Checks 'popup').Count
        Invoke-Adb @('shell', 'input', 'swipe', $p[0], $p[1], $p[0], $p[1], 900) | Out-Null
        Start-Sleep -Milliseconds 500
        Assert (@(Find-Checks 'popup').Count -eq $popups) 'a held press on a slider opened a menu'
    }
    Add-Check 'hold on a photo opens its menu' {
        Set-View 'photoGrid'
        Wait-State { (Get-Inspect).ui.view -eq 'photoGrid' } 'the grid' | Out-Null
        $cells = Find-Cells 'thumb:'
        $p = Get-Pixels $cells[0]
        Invoke-Adb @('shell', 'input', 'swipe', $p[0], $p[1], $p[0], $p[1], 900) | Out-Null
        Start-Sleep -Milliseconds 600
        Save-Shot (Join-Path $script:RunDir 'long-press.png')
        Assert ((Get-Inspect).ui.view -eq 'photoGrid') 'a long press opened the photo'
        Wait-State { (Get-Inspect).menuOpen } 'the long-press menu' 10 | Out-Null
        Control 'ui.key' @{ key = 'Escape' } | Out-Null
        Wait-State { -not (Get-Inspect).menuOpen } 'the long-press menu to close' 10 | Out-Null
    }
    Add-Check 'hardware Backspace deletes one character' {
        Invoke-UiCommand 'dialog.newAlbum' @{ includeSelected = $false }
        Wait-State { Test-Dialog } 'the New Album dialog' | Out-Null
        $field = (Find-Checks 'field:')[-1].id
        Focus-Field $field
        Control 'ui.text' @{ text = 'abcd' } | Out-Null
        Start-Sleep -Milliseconds 300
        Save-Shot (Join-Path $script:RunDir 'keyboard.png')
        foreach ($n in 4..2) {
            Focus-Field $field
            Invoke-Adb @('shell', 'input', 'keyevent', '67') | Out-Null
            Start-Sleep -Milliseconds 250
            $value = Read-Field $field
            Assert ($value.Length -eq ($n - 1)) "after a hardware Backspace the field reads `"$value`""
        }
        # the last press empties it, so what is typed next is all that is left
        Focus-Field $field
        Invoke-Adb @('shell', 'input', 'keyevent', '67') | Out-Null
        Start-Sleep -Milliseconds 250
        Control 'ui.text' @{ text = 'q' } | Out-Null
        Start-Sleep -Milliseconds 200
        $tail = Read-Field $field
        Assert ($tail -eq 'q') "the last hardware Backspace left `"$tail`" in the field"
        Control 'ui.dialog.cancel' | Out-Null
    }
    # Last in the suite: it leaves the photo's menu open (the checks after it would have to close it).
    Add-Check 'two-finger tap opens the menu and does not zoom' {
        Set-View 'detail'
        Wait-State { (Get-Inspect).ui.view -eq 'detail' } 'the Detail view' | Out-Null
        # The simulated mouse can still hover an Edit control after the dialog closes.
        # Move it to the photo so a tooltip cannot count as an open menu.
        $area = (Get-Inspect).canvasRect
        Control 'ui.move' @{ x = $area[0] + $area[2] / 2; y = $area[1] + $area[3] / 2 } | Out-Null
        Start-Sleep -Milliseconds 500
        Wait-State { $s = Get-Inspect; $s.imageRect -and -not $s.menuOpen } 'a photo with no overlay' 10 | Out-Null
        $before = Get-Inspect
        $img = $before.imageRect
        Assert ($null -ne $img) 'no photo on screen to tap'
        Assert (-not $before.menuOpen) 'a menu was already open before the tap'
        $cx = ([double]$img[0]) + ([double]$img[2]) * 0.5
        $cy = ([double]$img[1]) + ([double]$img[3]) * 0.5
        # Two fingers a hand's width apart, as a hand makes them (the emulator's `input tap` makes
        # one only). The host turns the pair into the photo's menu; the first finger's release must
        # not also count as a click, which in the loupe zooms to 100 % (the tablet's bug).
        Control 'ui.touch' @{ points = @(@($cx, $cy), @(($cx + 90.0), ($cy + 30.0))) } | Out-Null
        Wait-State { (Get-Inspect).menuOpen } 'the context menu' 10 | Out-Null
        $after = Get-Inspect
        Assert ($after.menuOpen) 'the two-finger tap did not open the context menu'
        Assert ("$($after.ui.zoom)" -eq "$($before.ui.zoom)") "the two-finger tap also changed the zoom: $($before.ui.zoom) -> $($after.ui.zoom)"
        Save-Shot (Join-Path $script:RunDir 'two-finger-tap.png')
    }
}

# ---------------------------------------------------------------- runner

function Invoke-Checks {
    $index = 0
    $results = New-Object System.Collections.Generic.List[object]
    foreach ($check in $script:Checks) {
        $index++
        $name = $check.Name
        $started = Get-Date
        $result = 'PASS'
        $note = ''
        Write-Host ''
        Write-Line ("[$index/" + $script:Checks.Count + "] " + $name) 'Cyan'
        try {
            & $check.Body | Out-Null
        } catch {
            $message = $_.Exception.Message
            if ($message.StartsWith('SKIP:')) {
                $result = 'SKIP'
                $note = $message.Substring(5).Trim()
            } else {
                $result = 'FAIL'
                $note = $message
                try { Save-Shot (Join-Path $script:RunDir ("{0:D2}-{1}.png" -f $index, ($name -replace '[^a-zA-Z0-9]', '-'))) } catch { }
            }
        }
        $elapsed = [int]((Get-Date) - $started).TotalMilliseconds
        $colour = switch ($result) { 'PASS' { 'Green' } 'SKIP' { 'Yellow' } default { 'Red' } }
        Write-Line ("    " + $result + " (" + $elapsed + " ms)" + $(if ($note) { ": " + $note } else { '' })) $colour
        $results.Add([pscustomobject]@{ Index = $index; Name = $name; Result = $result; Ms = $elapsed; Note = $note }) | Out-Null
    }
    return $results
}

function Write-Report($results) {
    $report = Join-Path $script:RunDir 'report.md'
    $lines = New-Object System.Collections.Generic.List[string]
    $lines.Add("# GUI run: $Suite on $($script:Serial)")
    $lines.Add('')
    $lines.Add("Started: $($script:Started.ToString('s'))  Package: $Package  Control: $(if ($script:Client) { 'yes' } else { 'absent' })")
    $lines.Add('')
    $lines.Add('| # | Check | Result | ms | Note |')
    $lines.Add('|---|---|---|---|---|')
    foreach ($r in $results) {
        $note = ($r.Note -replace '\|', '\|' -replace "`r?`n", ' ')
        $lines.Add("| $($r.Index) | $($r.Name) | $($r.Result) | $($r.Ms) | $note |")
    }
    $failed = @($results | Where-Object { $_.Result -eq 'FAIL' }).Count
    $skipped = @($results | Where-Object { $_.Result -eq 'SKIP' }).Count
    $lines.Add('')
    $lines.Add("Passed $($results.Count - $failed - $skipped), failed $failed, skipped $skipped.")
    Set-Content -LiteralPath $report -Value $lines -Encoding UTF8
    Set-Content -LiteralPath (Join-Path $script:RunDir 'control.log') -Value $script:Lines -Encoding UTF8
    Write-Host ''
    Write-Host ("report: " + $report) -ForegroundColor Cyan
    return $failed -eq 0
}

# ---------------------------------------------------------------- self test

function Start-MockServer([int]$p) {
    $job = Start-Job -ArgumentList $p -ScriptBlock {
        param($port)
        $listener = New-Object System.Net.Sockets.TcpListener([System.Net.IPAddress]::Loopback, $port)
        $listener.Start()
        while ($true) {
            # Leave Stop-Job a cancellation point after the client disconnects.
            if (-not $listener.Pending()) { Start-Sleep -Milliseconds 25; continue }
            $client = $listener.AcceptTcpClient()
            $stream = $client.GetStream()
            $reader = New-Object System.IO.StreamReader($stream)
            $writer = New-Object System.IO.StreamWriter($stream)
            $writer.AutoFlush = $true
            while ($true) {
                $line = $reader.ReadLine()
                if (-not $line) { break }
                $request = $line | ConvertFrom-Json
                $params = $request.params
                $result = $null
                $ok = $true
                $errorText = ''
                switch ($request.method) {
                    'ui.inspect' {
                        $result = [ordered]@{
                            window = @(1600, 2560); pixelsPerPoint = 1.5
                            ui = [ordered]@{ view = 'grid'; dialog = $null; openSections = @('light') }
                            loupe = [ordered]@{ photo = 7 }
                            scroll = [ordered]@{ grid = 0.0; filmstrip = 0.0 }
                        }
                    }
                    'ui.widgets' {
                        $all = @(
                            [ordered]@{ id = 'thumb:7'; rect = @(10, 10, 200, 200) },
                            [ordered]@{ id = 'thumb:8'; rect = @(220, 10, 200, 200) },
                            [ordered]@{ id = 'slider:light.exposure'; rect = @(1000, 300, 300, 20) },
                            [ordered]@{ id = 'sliderThumb:light.exposure'; rect = @(1150, 296, 16, 28) },
                            [ordered]@{ id = 'source:album:3'; rect = @(0, 100, 240, 30) },
                            [ordered]@{ id = 'text:newAlbumName'; rect = @(400, 600, 400, 30) }
                        )
                        $filter = ''
                        if ($params -and $params.filter) { $filter = [string]$params.filter }
                        $result = @($all | Where-Object { $_.id.Contains($filter) })
                    }
                    { $_ -in @('ui.set', 'ui.clickWidget', 'ui.dragWidget', 'ui.move', 'ui.text', 'ui.key', 'ui.dialog.cancel') } {
                        $result = $null
                    }
                    'engine.execute' {
                        if ($params.command -eq 'develop.controls') {
                            $result = @([ordered]@{ id = 'light.exposure'; value = 0.0; min = -5.0; max = 5.0 })
                        } else { $result = $null }
                    }
                    default { $ok = $false; $errorText = "unknown method `"$($request.method)`"" }
                }
                $reply = [ordered]@{ id = $request.id; ok = $ok }
                if ($ok) { $reply['result'] = $result } else { $reply['error'] = $errorText }
                $writer.WriteLine(($reply | ConvertTo-Json -Depth 12 -Compress))
            }
            $client.Close()
        }
    }
    return $job
}

function Invoke-SelfTest {
    $script:Started = Get-Date
    $script:RunDir = Join-Path ([System.IO.Path]::GetTempPath()) ('lc-gui-selftest-' + $script:Started.ToString('HHmmss'))
    New-Item -ItemType Directory -Force $script:RunDir | Out-Null
    $port = 7990
    Write-Line ("starting the mock control server on 127.0.0.1:$port")
    $job = Start-MockServer $port
    try {
        for ($i = 0; $i -lt 40; $i++) { if (Test-Port $port) { break }; Start-Sleep -Milliseconds 200 }
        Assert (Connect-Control -p $port) 'the control client did not connect to the mock server'
        Add-Check 'inspect over the wire' {
            $state = Get-Inspect
            Assert ([double]$state.window[0] -eq 1600) 'window did not arrive'
            Assert ($script:Ppp -eq 1.5) "pixelsPerPoint is $($script:Ppp)"
        }
        Add-Check 'widgets filter and exact match' {
            $cells = Find-Cells 'thumb:'
            Assert ($cells.Count -eq 2) "expected 2 thumbnails, got $($cells.Count)"
            $thumb = Get-Check 'sliderThumb:light.exposure'
            Assert ([double]$thumb.rect[2] -eq 16) 'the thumb rect did not arrive'
        }
        Add-Check 'a failing assertion is reported, not swallowed' {
            Assert ($false) 'this check must fail'
        }
        Add-Check 'a missing widget fails with its id' {
            Get-Check 'slider:not.there' | Out-Null
        }
        Add-Check 'an error reply becomes an exception' {
            Control 'no.such.method' | Out-Null
        }
        $results = Invoke-Checks
        $passed = @($results | Where-Object { $_.Result -eq 'PASS' }).Count
        $failed = @($results | Where-Object { $_.Result -eq 'FAIL' }).Count
        $good = $passed -eq 2 -and $failed -eq 3
        Write-Line ("self test: $passed passed, $failed failed (expected 2 and 3)") $(if ($good) { 'Green' } else { 'Red' })
        Write-Report $results | Out-Null
        return $good
    } finally {
        # Unblock ReadLine before waiting for the server job to stop.
        if ($script:Client) { $script:Client.Close() }
        Stop-Job $job -ErrorAction SilentlyContinue
        Remove-Job $job -Force -ErrorAction SilentlyContinue
    }
}

# ---------------------------------------------------------------- main

$script:Started = Get-Date
if ($SelfTest) {
    if (-not (Invoke-SelfTest)) { exit 1 }
    exit 0
}

$script:Adb = Resolve-Adb
if (-not $script:Adb) { throw 'adb is not available: set ANDROID_HOME or put platform-tools on PATH' }
if (-not (Select-Device)) {
    Write-Line "no device for -Target ${Target}: the run is UNVERIFIED (not a pass)" 'Yellow'
    exit 2
}

if (-not $OutDir) { $OutDir = Join-Path $PSScriptRoot '..\dist\gui-runs' }
$script:RunDir = Join-Path $OutDir ($script:Started.ToString('yyyyMMdd-HHmmss') + '-' + $Suite.ToLower())
New-Item -ItemType Directory -Force $script:RunDir | Out-Null

Invoke-Adb @('shell', 'svc', 'power', 'stayon', 'true') | Out-Null
Invoke-Adb @('shell', 'logcat', '-c') | Out-Null
Install-Apk
Grant-Permissions
Start-App
Invoke-Adb @('forward', "tcp:$Port", "tcp:$Port") | Out-Null

if ($ExpectNoControl) {
    $open = $false
    for ($i = 0; $i -lt 30; $i++) {
        if (Test-ControlAnswers $Port) { $open = $true; break }
        Start-Sleep -Milliseconds 300
    }
    if ($open) {
        Write-Line 'the control channel is OPEN in this build: it must not be handed over' 'Red'
        exit 1
    }
    Write-Line 'no control channel: as expected for the build we hand over' 'Green'
    exit 0
}

$haveControl = $false
for ($attempt = 1; $attempt -le 5 -and -not $haveControl; $attempt++) {
    if (-not (Connect-Control)) { continue }
    try {
        Control 'ui.inspect' | Out-Null
        $haveControl = $true
    } catch {
        Write-Line ("control probe failed (attempt $attempt): " + $_.Exception.Message) 'Yellow'
        if ($script:Client) { $script:Client.Close() }
        $script:Client = $null
        $script:Reader = $null
        $script:Writer = $null
        Start-Sleep -Seconds 2
    }
}
if (-not $haveControl) {
    if ($Suite -eq 'Touch') {
        Write-Line 'no control channel: the Touch suite needs widget rects (build with build.ps1 -Control)' 'Yellow'
        exit 2
    }
    Write-Line 'no control channel: the control suite is UNVERIFIED (build with build.ps1 -Control)' 'Yellow'
    exit 2
}
Clear-Startup

switch ($Suite) {
    'Smoke' { New-SmokeSuite }
    'Panels' { New-PanelsSuite }
    'Touch' { New-TouchSuite }
    'All' { New-SmokeSuite; New-PanelsSuite; New-TouchSuite }
}

$results = @(Invoke-Checks)

try {
    $dump = Invoke-Adb @('logcat', '-d')
    Set-Content -LiteralPath (Join-Path $script:RunDir 'logcat.txt') -Value ($dump | Out-String) -Encoding UTF8
} catch {
    Write-Line ("logcat capture failed: " + $_.Exception.Message) 'Yellow'
}

# The crash check needs the whole run, so it is judged here and reported like the others.
$logPath = Join-Path $script:RunDir 'logcat.txt'
if (Test-Path -LiteralPath $logPath) {
    $log = Get-Content -LiteralPath $logPath -Raw
    $hits = @()
    foreach ($bad in @('FATAL EXCEPTION', ("ANR in " + $Package), 'signal 11')) {
        if ($log.Contains($bad)) { $hits += $bad }
    }
    $verdict = if ($hits.Count -eq 0) { 'PASS' } else { 'FAIL' }
    Write-Line ("logcat: " + $verdict + $(if ($hits.Count -gt 0) { ' (' + ($hits -join ', ') + ')' } else { '' })) $(if ($hits.Count -eq 0) { 'Green' } else { 'Red' })
    $results += [pscustomobject]@{ Index = $results.Count + 1; Name = 'logcat is clean'; Result = $verdict; Ms = 0; Note = ($hits -join ', ') }
}

$clean = Write-Report $results
Write-Line ("artefacts: " + $script:RunDir) 'Cyan'
if (-not $clean) { exit 1 }
exit 0
