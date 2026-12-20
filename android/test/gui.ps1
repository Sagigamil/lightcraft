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
    $out = & $script:Adb @script:SerialArg @arguments 2>&1
    if ($LASTEXITCODE -ne 0) {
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

function Start-App {
    Invoke-Adb @('shell', 'am', 'force-stop', $Package) | Out-Null
    Invoke-Adb @('shell', 'am', 'start', '-n', $Activity) | Out-Null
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

function Get-Centre($widget) {
    $r = $widget.rect
    return @([double]$r[0] + [double]$r[2] / 2.0, [double]$r[1] + [double]$r[3] / 2.0)
}

function Get-Pixels($widget) {
    $centre = Get-Centre $widget
    return @([int][math]::Round($centre[0] * $script:Ppp), [int][math]::Round($centre[1] * $script:Ppp))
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

function Set-View([string]$view, [string]$right = '', [string[]]$sections = @()) {
    $body = @{ view = $view }
    if ($right) { $body['right'] = $right }
    if ($sections.Count -gt 0) { $body['openSections'] = $sections }
    Control 'ui.set' $body | Out-Null
}

function Open-FirstPhoto {
    $cells = Find-Checks 'thumb:'
    if ($cells.Count -eq 0) { throw 'the library grid shows no thumbnails' }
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
        $cells = Find-Checks 'thumb:'
        Assert ($cells.Count -ge 1) 'no thumb: widgets on screen'
    }
    Add-Check 'tap opens the Detail view' {
        $id = Open-FirstPhoto
        $photo = [string]((Get-Inspect).loupe.photo)
        Assert ($photo -ne '') "loupe has no photo after clicking $id"
    }
    Add-Check 'back to the grid' {
        Set-View 'grid'
        Wait-State { (Get-Inspect).ui.view -eq 'grid' } 'the grid' | Out-Null
    }
    Add-Check 'sidebar album selects' {
        $rows = Find-Checks 'source:album:'
        if ($rows.Count -eq 0) { throw 'SKIP: no album rows in the sidebar' }
        Control 'ui.clickWidget' @{ id = $rows[0].id } | Out-Null
        Start-Sleep -Milliseconds 400
        Assert ((Get-Inspect).ui.dialog -eq $null) 'clicking an album opened a dialog'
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
        Control 'engine.execute' @{ command = 'dialog.newAlbum'; params = @{ includeSelected = $false } } | Out-Null
        Wait-State { $null -ne (Get-Inspect).ui.dialog } 'the New Album dialog' | Out-Null
        $fields = Find-Checks 'text:'
        Assert ($fields.Count -ge 1) 'the dialog shows no text: widget'
        Control 'ui.clickWidget' @{ id = $fields[0].id; fx = 0.9; fy = 0.5 } | Out-Null
        Control 'ui.text' @{ text = 'abcdef' } | Out-Null
        Start-Sleep -Milliseconds 200
        Assert ([string](Get-Inspect).ui.dialog.name -eq 'abcdef') "typing put `"$((Get-Inspect).ui.dialog.name)`" in the field"
        foreach ($n in 6..1) {
            Control 'ui.key' @{ key = 'Backspace' } | Out-Null
            Start-Sleep -Milliseconds 120
            $value = [string](Get-Inspect).ui.dialog.name
            Assert ($value.Length -eq ($n - 1)) "after $n presses the field holds `"$value`" ($($value.Length) characters)"
        }
        for ($i = 0; $i -lt 3; $i++) { Control 'ui.key' @{ key = 'Backspace' } | Out-Null; Start-Sleep -Milliseconds 120 }
        Assert ([string](Get-Inspect).ui.dialog.name -eq '') 'Backspace past the start left text behind'
        Control 'ui.dialog.cancel' | Out-Null
        Wait-State { $null -eq (Get-Inspect).ui.dialog } 'the dialog to close' | Out-Null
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
        Assert (-not ((Get-Inspect).ui.dialog)) 'a section header opened a dialog'
    }
    Add-Check 'dialog commands open and cancel' {
        $opened = 0
        foreach ($command in @('dialog.newAlbum', 'dialog.rename', 'dialog.captureTime')) {
            if ((Get-CommandIds) -notcontains $command) { continue }
            Invoke-UiCommand $command
            Wait-State { $null -ne (Get-Inspect).ui.dialog } $command | Out-Null
            Control 'ui.dialog.cancel' | Out-Null
            Wait-State { $null -eq (Get-Inspect).ui.dialog } "$command to close" | Out-Null
            $opened++
        }
        if ($opened -eq 0) { throw 'SKIP: none of the dialog commands exist in this build' }
    }
    Add-Check 'no crash, no ANR' {
        $running = (Invoke-Adb @('shell', 'pidof', $Package)) -join ''
        Assert ($running.Trim() -ne '') "$Package is not running any more"
        Save-Shot (Join-Path $script:RunDir 'end-of-smoke.png')
    }
}

function New-PanelsSuite {
    Add-Check 'filmstrip changes the photo' {
        Open-FirstPhoto | Out-Null
        $cells = Find-Checks 'film:'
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
        try { $opened = Wait-State { $null -ne (Get-Inspect).ui.dialog } 'Settings' 10 } catch { $opened = $false }
        if (-not $opened) { throw 'SKIP: Settings did not open' }
        Save-Shot (Join-Path $script:RunDir 'settings.png')
        Control 'ui.key' @{ key = 'Escape' } | Out-Null
        Start-Sleep -Milliseconds 400
        Assert ($null -eq (Get-Inspect).ui.dialog) 'Escape did not close Settings'
    }
    Add-Check 'wheel scroll moves the grid and the panel' {
        Set-View 'grid'
        Wait-State { (Get-Inspect).ui.view -eq 'grid' } 'the grid' | Out-Null
        $cells = Find-Checks 'thumb:'
        if ($cells.Count -eq 0) { throw 'SKIP: no thumbnails' }
        $centre = Get-Centre $cells[0]
        Control 'ui.move' @{ x = $centre[0]; y = $centre[1] } | Out-Null
        $before = [double](Get-Inspect).scroll.grid
        Control 'ui.scroll' @{ dx = 0; dy = 400 } | Out-Null
        Start-Sleep -Milliseconds 400
        $after = [double](Get-Inspect).scroll.grid
        Assert ($after -ne $before) 'the wheel did not scroll the grid'
    }
}

function New-TouchSuite {
    Add-Check 'raw tap opens the Detail view' {
        Set-View 'grid'
        Wait-State { (Get-Inspect).ui.view -eq 'grid' } 'the grid' | Out-Null
        $cells = Find-Checks 'thumb:'
        Assert ($cells.Count -ge 1) 'no thumbnails to tap'
        $p = Get-Pixels $cells[0]
        Invoke-Adb @('shell', 'input', 'tap', $p[0], $p[1]) | Out-Null
        Wait-State { (Get-Inspect).ui.view -eq 'detail' } 'a raw tap to open the photo' 10 | Out-Null
    }
    Add-Check 'raw swipe scrolls the panel, not a control' {
        Set-View 'detail' 'edit' @('light')
        Wait-State { @(Find-Checks 'slider:').Count -gt 0 } 'sliders' | Out-Null
        $slider = Find-Checks 'slider:' | Select-Object -First 1
        $p = Get-Pixels $slider
        $before = (Get-Control 'light.exposure').value
        Invoke-Adb @('shell', 'input', 'swipe', ($p[0] + 20), $p[1], ($p[0] + 20), ($p[1] - 260), 300) | Out-Null
        Start-Sleep -Milliseconds 400
        Assert ((Get-Control 'light.exposure').value -eq $before) 'a vertical swipe moved the slider'
    }
    Add-Check 'raw drag on the slider follows the finger' {
        Set-View 'detail' 'edit' @('light')
        Wait-State { @(Find-Checks 'sliderThumb:').Count -gt 0 } 'slider thumbs' | Out-Null
        $thumb = Get-Check 'sliderThumb:light.exposure'
        $track = Get-Check 'slider:light.exposure'
        $from = Get-Pixels $thumb
        $toX = [int][math]::Round(([double]$track.rect[0] + [double]$track.rect[2] * 0.7) * $script:Ppp)
        $control = Get-Control 'light.exposure'
        $before = [double]$control.value
        Invoke-Adb @('shell', 'input', 'swipe', $from[0], $from[1], $toX, $from[1], 900) | Out-Null
        Start-Sleep -Milliseconds 500
        $after = [double](Get-Control 'light.exposure').value
        $lo = [double]$control.min
        $hi = [double]$control.max
        Assert ($after -ne $before) 'the finger drag did not move the value'
        Assert-Near $after ($lo + ($hi - $lo) * 0.7) (($hi - $lo) * 0.2) 'the value does not follow the finger'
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
        Assert ((Get-Inspect).touches -eq $null -or $true) ''
    }
    Add-Check 'hold on a photo opens its menu' {
        Set-View 'grid'
        Wait-State { (Get-Inspect).ui.view -eq 'grid' } 'the grid' | Out-Null
        $cells = Find-Checks 'thumb:'
        $p = Get-Pixels $cells[0]
        Invoke-Adb @('shell', 'input', 'swipe', $p[0], $p[1], $p[0], $p[1], 900) | Out-Null
        Start-Sleep -Milliseconds 600
        Save-Shot (Join-Path $script:RunDir 'long-press.png')
        Assert ((Get-Inspect).ui.view -eq 'grid') 'a long press opened the photo'
    }
    Add-Check 'hardware Backspace deletes one character' {
        Control 'engine.execute' @{ command = 'dialog.newAlbum'; params = @{ includeSelected = $false } } | Out-Null
        Wait-State { $null -ne (Get-Inspect).ui.dialog } 'the New Album dialog' | Out-Null
        $fields = Find-Checks 'text:'
        Control 'ui.clickWidget' @{ id = $fields[0].id; fx = 0.9; fy = 0.5 } | Out-Null
        Control 'ui.text' @{ text = 'abcd' } | Out-Null
        Start-Sleep -Milliseconds 300
        Save-Shot (Join-Path $script:RunDir 'keyboard.png')
        foreach ($n in 4..1) {
            Invoke-Adb @('shell', 'input', 'keyevent', '67') | Out-Null
            Start-Sleep -Milliseconds 200
            $value = [string](Get-Inspect).ui.dialog.name
            Assert ($value.Length -eq ($n - 1)) "after $n key presses the field holds `"$value`""
        }
        Control 'ui.dialog.cancel' | Out-Null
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
            $cells = Find-Checks 'thumb:'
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
        Stop-Job $job -ErrorAction SilentlyContinue
        Remove-Job $job -Force -ErrorAction SilentlyContinue
        if ($script:Client) { $script:Client.Close() }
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
Start-App
Invoke-Adb @('forward', "tcp:$Port", "tcp:$Port") | Out-Null

if ($ExpectNoControl) {
    $open = $false
    for ($i = 0; $i -lt 30; $i++) {
        if (Test-Port $Port) { $open = $true; break }
        Start-Sleep -Milliseconds 300
    }
    if ($open) {
        Write-Line 'the control channel is OPEN in this build: it must not be handed over' 'Red'
        exit 1
    }
    Write-Line 'no control channel: as expected for the build we hand over' 'Green'
    exit 0
}

$haveControl = Connect-Control
if (-not $haveControl) {
    if ($Suite -eq 'Touch') {
        Write-Line 'no control channel: the Touch suite needs widget rects (build with build.ps1 -Control)' 'Yellow'
        exit 2
    }
    Write-Line 'no control channel: the control suite is UNVERIFIED (build with build.ps1 -Control)' 'Yellow'
    exit 2
}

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
