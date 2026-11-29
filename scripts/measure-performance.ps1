<#
.SYNOPSIS
  Compares portable DeskCrate builds on an interactive Windows desktop.
.DESCRIPTION
  Generates real NTFS fixture folders under a unique temporary directory and uses
  its own portable config. Each round tests executables in alternating order.
  Raster timings observe changed screen pixels in a grid. Geometry timings observe
  its window height. Neither measures display scanout or hardware input latency.
  Test windows are temporarily raised without activation. Leave the pointer
  outside the test windows and keep other activity steady during paired runs.
  Use -RecoveryCycles, -SoakSeconds and -Thumbnails for a separate stress run.
  -Zoom checks builds with message-based Ctrl+wheel and partial-detent support.
  -TraceCache enables application logging in the isolated copies for diagnosis.
  -CaptureRaster writes test-grid images over an opaque temporary backdrop.
  -DragDrop briefly moves and restores the pointer to test a native folder drop
  between two unobstructed fixture windows. Keep the pointer and keys untouched.
.EXAMPLE
  pwsh scripts/measure-performance.ps1 -Executable @('C:\builds\before.exe', 'C:\builds\after.exe') -Scenario @('100x1', '10000x4')
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string[]]$Executable,
    [string[]]$Scenario = @('100x1', '10000x4'),
    [ValidateRange(1, 20)][int]$Rounds = 3,
    [ValidateRange(1, 120)][int]$IdleSeconds = 3,
    [ValidateRange(1, 30)][int]$RefreshBursts = 3,
    [ValidateRange(0, 600)][int]$SoakSeconds = 0,
    [ValidateRange(0, 100)][int]$RecoveryCycles = 0,
    [switch]$Thumbnails,
    [switch]$Zoom,
    [switch]$TraceCache,
    [switch]$CaptureRaster,
    [switch]$DragDrop,
    [string]$JsonPath
)

$ErrorActionPreference = 'Stop'
if (-not $IsWindows -or -not [Environment]::UserInteractive) { throw 'Run in an interactive Windows session with PowerShell 7.' }
if ((Get-Process -Name deskcrate -ErrorAction SilentlyContinue) -or
    (Get-ItemProperty -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' -Name DeskCrate -ErrorAction SilentlyContinue)) {
    throw 'Run in a Windows account without a running DeskCrate instance or a DeskCrate startup entry.'
}

if (-not ('DeskCrateBench.Win32' -as [type])) { Add-Type -Path (Join-Path $PSScriptRoot 'perf-native.cs') }
if ([DeskCrateBench.Win32]::HasDeskCrateHost()) { throw 'Close the DeskCrate instance in this desktop session first.' }
$previousDpiContext = [DeskCrateBench.Win32]::SetThreadDpiAwarenessContext([IntPtr](-4))
if ($previousDpiContext -eq [IntPtr]::Zero) { throw 'Cannot establish a per-monitor aware measurement thread.' }

$utf8 = [Text.UTF8Encoding]::new($false)
$temp = Join-Path ([IO.Path]::GetTempPath()) ('DeskCrate-Perf-' + [Guid]::NewGuid().ToString('N'))
$watch = [Diagnostics.Stopwatch]::StartNew()
$runs = [Collections.Generic.List[object]]::new()

function Get-Stats([Diagnostics.Process]$Process) {
    $Process.Refresh()
    $memory = [DeskCrateBench.Win32]::Memory($Process.Handle)
    [pscustomobject]@{
        CpuMs = $Process.TotalProcessorTime.TotalMilliseconds
        CpuCycles = [DeskCrateBench.Win32]::Cycles($Process.Handle)
        PrivateBytes = $memory.PrivateUsage.ToUInt64()
        PeakPrivateBytes = $memory.PeakPagefileUsage.ToUInt64()
        WorkingSetBytes = $memory.WorkingSetSize.ToUInt64()
        PeakWorkingSetBytes = $memory.PeakWorkingSetSize.ToUInt64()
        Handles = $Process.HandleCount
        GdiObjects = [DeskCrateBench.Win32]::GetGuiResources($Process.Handle, 0)
        UserObjects = [DeskCrateBench.Win32]::GetGuiResources($Process.Handle, 1)
        Threads = $Process.Threads.Count
    }
}

function Wait-Probe([scriptblock]$Condition, [string]$Description) {
    $limit = $watch.Elapsed.TotalMilliseconds + 12000
    do {
        if ($proc.HasExited) { throw "DeskCrate exited during $Description (code $($proc.ExitCode))." }
        $value = & $Condition
        if ($value) { return $value }
        $poll.Sleep()
    } while ($watch.Elapsed.TotalMilliseconds -lt $limit)
    throw "Timed out waiting for $Description. Ensure the test windows remain visible."
}

function Compare-Window([IntPtr]$Window, [DeskCrateBench.PixelProbe]$Probe) {
    $bounds = [DeskCrateBench.Win32]::Bounds($Window)
    $Probe.Hash($bounds.Left + $sampleX, $bounds.Top + $sampleY)
}

function Invoke-Run($Image, $Case, [int]$Round) {
    $runDir = Join-Path $temp "$($Case.Name)-$Round-$($Image.Index)"
    [void][IO.Directory]::CreateDirectory($runDir)
    $binary = Join-Path $runDir 'deskcrate.exe'
    [IO.File]::Copy($Image.FrozenPath, $binary)
    $configPath = Join-Path $runDir 'config.toml'
    $fixture = @'
[general]
mode = 'desktop'
theme = 'dark'
hotkey = ''
autostart = false
log = false
language = 'en-US'

[appearance]
material = 'solid'
thumbnails = false

[sort]
enabled = false
dry_run = true

'@
    $startHashes = @{}
    $measurement = [ordered]@{
        Variant = $Image.Index
        Scenario = $Case.Name
        Round = $Round
        Fixture = $Case.Folders
    }
    for ($i = 0; $i -lt $Case.WindowCount; $i++) {
        $leftDip = 22 + 328 * ($i % $columns)
        $topDip = 22 + 356 * [math]::Floor($i / $columns)
        $pathLiteral = ConvertTo-Json -InputObject $Case.Folders[$i] -Compress
        $fixture += @"

[[grid]]
id = 'grid-$i'
title = 'DeskCrate Benchmark $i'
path = $pathLiteral
x = $leftDip
y = $topDip
w = 314
h = 342
collapse = 'click'
collapsed = false
lock_position = true
lock_size = true
"@ + "`n"
        $startHashes[$i] = $pixelProbe.Hash($work.Left + [int]($leftDip * $dpiScale) + $sampleX,
            $work.Top + [int]($topDip * $dpiScale) + $sampleY)
    }
    if ($Thumbnails) { $fixture = $fixture.Replace('thumbnails = false', 'thumbnails = true') }
    if ($TraceCache) { $fixture = $fixture.Replace('log = false', 'log = true') }
    [IO.File]::WriteAllText($configPath, $fixture, $utf8)

    $start = [Diagnostics.ProcessStartInfo]::new($binary)
    $start.UseShellExecute = $false
    $start.WorkingDirectory = $runDir
    $startMark = $watch.Elapsed.TotalMilliseconds
    $proc = [Diagnostics.Process]::Start($start)
    $hostWindow = [IntPtr]::Zero
    try {
        $hostWindow = Wait-Probe { [DeskCrateBench.Win32]::Windows($proc.Id, 'DeskCrateHost', $false) | Select-Object -First 1 } 'host window'
        $measurement.HostWindowMs = $watch.Elapsed.TotalMilliseconds - $startMark
        $gridWindows = @(Wait-Probe {
            $list = [DeskCrateBench.Win32]::Windows($proc.Id, 'DeskCrateGrid', $true)
            if ($list.Length -eq $Case.WindowCount) { $list }
        } 'all grid windows') | Sort-Object { [DeskCrateBench.Win32]::Bounds($_).Top }, { [DeskCrateBench.Win32]::Bounds($_).Left }
        $measurement.GridWindowsMs = $watch.Elapsed.TotalMilliseconds - $startMark
        foreach ($w in $gridWindows) { [DeskCrateBench.Win32]::Expose($w) }
        for ($i = 0; $i -lt $gridWindows.Count; $i++) {
            $w = $gridWindows[$i]
            $before = $startHashes[$i]
            $bounds = [DeskCrateBench.Win32]::Bounds($w)
            [void](Wait-Probe {
                $pixelProbe.HasBrightContent($bounds.Left + $sampleX, $bounds.Top + $sampleY) -and
                    (Compare-Window $w $pixelProbe) -ne $before
            } 'first visible file tiles')
        }
        $measurement.GridRasterMs = $watch.Elapsed.TotalMilliseconds - $startMark
        $measurement.Startup = Get-Stats $proc

        Start-Sleep -Seconds 5
        $idle = Get-Stats $proc
        $idleStart = $watch.Elapsed.TotalMilliseconds
        Start-Sleep -Seconds $IdleSeconds
        $measurement.IdleDurationMs = $watch.Elapsed.TotalMilliseconds - $idleStart
        $measurement.Idle = Get-Stats $proc
        $measurement.IdleCpuMs = $measurement.Idle.CpuMs - $idle.CpuMs
        $measurement.IdleCpuCycles = $measurement.Idle.CpuCycles - $idle.CpuCycles
        if ($CaptureRaster) {
            $measurement.SteadyRasters = @(for ($i = 0; $i -lt $gridWindows.Count; $i++) {
                $bounds = [DeskCrateBench.Win32]::Bounds($gridWindows[$i])
                $screenX = $bounds.Left + $rasterInset
                $screenY = $bounds.Top + $rasterInset
                $backdrop = [DeskCrateBench.Win32]::CreateBackdrop($bounds)
                try {
                    [void](Wait-Probe {
                        [DeskCrateBench.Win32]::IsExposed($backdrop, $screenX, $screenY, $steadyWidth, $steadyHeight) -and
                            $steadyProbe.IsBlack($screenX, $screenY)
                    } 'opaque test backdrop')
                    [DeskCrateBench.Win32]::Expose($gridWindows[$i])
                    [void](Wait-Probe {
                        [DeskCrateBench.Win32]::IsExposed($gridWindows[$i], $screenX, $screenY, $steadyWidth, $steadyHeight) -and
                            -not $steadyProbe.IsBlack($screenX, $screenY)
                    } 'unobstructed test-grid raster')
                    $hash = $steadyProbe.Hash($screenX, $screenY)
                    $bitmap = Join-Path $runDir "grid-$i.bmp"
                    $steadyProbe.WriteBitmap($bitmap)
                    [pscustomobject]@{ Path = $bitmap; Hash = $hash.ToString('X16') }
                } finally {
                    [DeskCrateBench.Win32]::CloseBackdrop($backdrop)
                }
            })
        }

        # Mutate an existing entry repeatedly, then create a sorted-first folder.
        # Its icon/text visibly changes the sample when the watcher refreshes.
        $measurement.RefreshChangedRasterMs = [Collections.Generic.List[double]]::new()
        $measurement.RefreshBurstCpuMs = [Collections.Generic.List[double]]::new()
        $measurement.RefreshBurstCpuCycles = [Collections.Generic.List[double]]::new()
        $markerNames = [Collections.Generic.List[string]]::new()
        try {
            for ($burst = 0; $burst -lt $RefreshBursts; $burst++) {
                $oldHashes = foreach ($w in $gridWindows) { Compare-Window $w $pixelProbe }
                $beforeCpu = Get-Stats $proc
                $lastWrite = 0
                foreach ($folder in $Case.Folders) {
                    for ($n = 0; $n -lt 20; $n++) {
                        [IO.File]::SetLastWriteTimeUtc((Join-Path $folder "Report $n sample.txt"), [datetime]::UtcNow)
                    }
                    $marker = Join-Path $folder ('{0:D3}-watch-marker' -f (99 - $burst))
                    [void][IO.Directory]::CreateDirectory($marker)
                    $markerNames.Add($marker)
                    $lastWrite = $watch.Elapsed.TotalMilliseconds
                }
                for ($i = 0; $i -lt $gridWindows.Count; $i++) {
                    $w = $gridWindows[$i]
                    $before = @($oldHashes)[$i]
                    [void](Wait-Probe { (Compare-Window $w $pixelProbe) -ne $before } 'changed grid pixels after watched file activity')
                }
                $measurement.RefreshChangedRasterMs.Add($watch.Elapsed.TotalMilliseconds - $lastWrite)
                $afterCpu = Get-Stats $proc
                $measurement.RefreshBurstCpuMs.Add($afterCpu.CpuMs - $beforeCpu.CpuMs)
                $measurement.RefreshBurstCpuCycles.Add([double]($afterCpu.CpuCycles - $beforeCpu.CpuCycles))
                Start-Sleep -Milliseconds 300
            }
        } finally {
            # Put this run's exact markers beside its config so the next binary
            # starts with the same visible set of files.
            for ($i = 0; $i -lt $markerNames.Count; $i++) {
                [IO.Directory]::Move($markerNames[$i], (Join-Path $runDir "refresh-marker-$i"))
            }
        }
        Start-Sleep -Milliseconds 600

        $grid = $gridWindows[0]
        $rect = [DeskCrateBench.Win32]::Bounds($grid)
        $filterTimings = [Collections.Generic.List[double]]::new()
        $beforeCpu = Get-Stats $proc
        for ($i = 0; $i -lt 6; $i++) {
            $unfiltered = Compare-Window $grid $pixelProbe
            $filter = $watch.Elapsed.TotalMilliseconds
            [DeskCrateBench.Win32]::Post($grid, 0x0102, 122, 0) # WM_CHAR 'z', absent from every fixture filename.
            [void](Wait-Probe { (Compare-Window $grid $pixelProbe) -ne $unfiltered } 'filtered grid raster')
            $filterTimings.Add($watch.Elapsed.TotalMilliseconds - $filter)
            [DeskCrateBench.Win32]::Post($grid, 0x0100, 0x1b, 0) # Escape clears the filter.
            [void](Wait-Probe {
                $pixelProbe.HasBrightContent($rect.Left + $sampleX, $rect.Top + $sampleY)
            } 'file tiles after clearing the filter')
        }
        $afterCpu = Get-Stats $proc
        $measurement.FilterToRasterMs = $filterTimings
        $measurement.FilterCpuCycles = $afterCpu.CpuCycles - $beforeCpu.CpuCycles

        if ($DragDrop) {
            $target = $gridWindows[1]
            $leaf = 'DeskCrate Drag Probe ' + [Guid]::NewGuid().ToString('N')
            $original = Join-Path $Case.Folders[0] $leaf
            $moved = Join-Path $Case.Folders[1] $leaf
            $before = Compare-Window $grid $pixelProbe
            [void][IO.Directory]::CreateDirectory($original)
            [IO.File]::WriteAllText((Join-Path $original 'payload.txt'), 'DeskCrate disposable drag test', $utf8)
            [void](Wait-Probe { (Compare-Window $grid $pixelProbe) -ne $before } 'drag fixture displayed')
            [DeskCrateBench.Win32]::DragDrop($grid, $target, [int](36 * $dpiScale), [int](65 * $dpiScale), [int](18 * $dpiScale))
            $payload = Join-Path $moved 'payload.txt'
            [void](Wait-Probe { [IO.File]::Exists($payload) -and -not [IO.Directory]::Exists($original) } 'Shell moved the folder between grid targets')
            if ([IO.File]::ReadAllText($payload) -ne 'DeskCrate disposable drag test') { throw 'Drag payload contents changed.' }
            $measurement.NativeDragDrop = 'pass'
            [IO.Directory]::Move($moved, (Join-Path $runDir 'drag-artifact'))
            Start-Sleep -Milliseconds 600
        }

        if ($RecoveryCycles -gt 0) {
            # Renames are handled by the actual inline editor and IFileOperation.
            $leaf = if ($Thumbnails) { '0 Image 0.bmp' } else { 'Report 0 sample.txt' }
            $original = Join-Path $Case.Folders[0] $leaf
            $renamed = Join-Path $Case.Folders[0] ('BenchRename' + [IO.Path]::GetExtension($original))
            $tile = [DeskCrateBench.Win32]::Point([int](36 * $dpiScale), [int](65 * $dpiScale))
            [DeskCrateBench.Win32]::Post($grid, 0x0201, 1, $tile)
            [DeskCrateBench.Win32]::Post($grid, 0x0202, 0, $tile)
            [DeskCrateBench.Win32]::Post($grid, 0x0100, 0x71, 0) # F2.
            foreach ($letter in 'BenchRename'.ToCharArray()) {
                [DeskCrateBench.Win32]::Post($grid, 0x0102, [int]$letter, 0)
            }
            [DeskCrateBench.Win32]::Post($grid, 0x0100, 0x0d, 0) # Enter.
            [void](Wait-Probe { [IO.File]::Exists($renamed) -and -not [IO.File]::Exists($original) } 'native inline rename')
            $measurement.NativeRename = 'pass'
            [IO.File]::Move($renamed, $original)
            Start-Sleep -Milliseconds 600
        }

        if ($DragDrop -or $RecoveryCycles -gt 0) {
            # Native actions can activate the source and then put desktop grids
            # behind foreground windows again. Bring our probes back on screen.
            foreach ($w in $gridWindows) { [DeskCrateBench.Win32]::Expose($w) }
            [void](Wait-Probe {
                [DeskCrateBench.Win32]::IsExposed($grid, $rect.Left + $sampleX, $rect.Top + $sampleY,
                    [int](100 * $dpiScale), [int](74 * $dpiScale))
            } 'unobstructed grid after native operations')
        }

        $ptr = [DeskCrateBench.Win32]::Point($rect.Left + [int](90 * $dpiScale), $rect.Top + [int](115 * $dpiScale))
        $beforeCpu = Get-Stats $proc
        $lastHash = Compare-Window $grid $pixelProbe
        $scroll = $watch.Elapsed.TotalMilliseconds
        $nextPost = $scroll
        $lastSample = $scroll
        $posts = 0
        $changed = [Collections.Generic.List[double]]::new()
        $captureGaps = [Collections.Generic.List[double]]::new()
        while (($watch.Elapsed.TotalMilliseconds - $scroll) -lt 1100) {
            $now = $watch.Elapsed.TotalMilliseconds
            if ($posts -lt 36 -and $now -ge $nextPost) {
                [DeskCrateBench.Win32]::Post($grid, 0x020a, (-120 -shl 16), $ptr)
                $posts++
                $nextPost = $now + 16
            }
            $hash = Compare-Window $grid $pixelProbe
            $observed = $watch.Elapsed.TotalMilliseconds
            $captureGaps.Add($observed - $lastSample)
            $lastSample = $observed
            if ($hash -ne $lastHash) {
                $changed.Add($observed - $scroll)
                $lastHash = $hash
            }
            $poll.Sleep()
        }
        if ($changed.Count -lt 2) { throw 'Scroll probe did not observe enough raster updates.' }
        $afterCpu = Get-Stats $proc
        $measurement.ScrollCpuMs = $afterCpu.CpuMs - $beforeCpu.CpuMs
        $measurement.ScrollCpuCycles = $afterCpu.CpuCycles - $beforeCpu.CpuCycles
        $measurement.ScrollPosts = $posts
        $measurement.ScrollRasterTimestampsMs = $changed
        $measurement.ScrollCaptureGapsMs = $captureGaps

        # Ctrl+wheel native code uses the thread's actual modifier state. The
        # harness avoids changing the user's modifier keys; click the grid's fold
        # button and observe the real bounds of the animated test window instead.
        $click = [DeskCrateBench.Win32]::Point($rect.Width - [int](24 * $dpiScale), [int](18 * $dpiScale))
        $beforeCpu = Get-Stats $proc
        $fold = $watch.Elapsed.TotalMilliseconds
        [DeskCrateBench.Win32]::Post($grid, 0x0201, 1, $click)
        [DeskCrateBench.Win32]::Post($grid, 0x0202, 0, $click)
        $lastHeight = $rect.Height
        $geometry = [Collections.Generic.List[double]]::new()
        $geometryGaps = [Collections.Generic.List[double]]::new()
        $lastSample = $fold
        while (($watch.Elapsed.TotalMilliseconds - $fold) -lt 650) {
            $height = [DeskCrateBench.Win32]::Bounds($grid).Height
            $observed = $watch.Elapsed.TotalMilliseconds
            $geometryGaps.Add($observed - $lastSample)
            $lastSample = $observed
            if ($height -ne $lastHeight) {
                $geometry.Add($observed - $fold)
                $lastHeight = $height
            }
            $poll.Sleep()
        }
        if ($geometry.Count -lt 2 -or $lastHeight -gt [int](56 * $dpiScale)) { throw 'Capsule did not reach the folded height.' }
        $afterCpu = Get-Stats $proc
        $measurement.FoldCpuMs = $afterCpu.CpuMs - $beforeCpu.CpuMs
        $measurement.FoldCpuCycles = $afterCpu.CpuCycles - $beforeCpu.CpuCycles
        $measurement.FoldGeometryTimestampsMs = $geometry
        $measurement.FoldCaptureGapsMs = $geometryGaps

        # A comment-preserving config edit is not needed for this generated file.
        # Verify external hot reload by observing a new distinct height on grid zero.
        $reload = $watch.Elapsed.TotalMilliseconds
        [IO.File]::WriteAllText($configPath, [regex]::new('(?m)^h = 342$').Replace($fixture, 'h = 314', 1), $utf8)
        # The application's fold handler persists this fixture grid's collapsed bit.
        # Replacing the file with the original expanded config reverses it.
        [void](Wait-Probe { ([DeskCrateBench.Win32]::Bounds($grid).Height) -eq [int](314 * $dpiScale) } 'hot-reloaded grid geometry')
        $measurement.HotReloadGeometryMs = $watch.Elapsed.TotalMilliseconds - $reload

        if ($Zoom) {
            # Tests builds that accept WM_MOUSEWHEEL's MK_CONTROL flag and
            # accumulate subdetent deltas without modifying physical keys.
            Start-Sleep -Milliseconds 650
            $before = Compare-Window $grid $pixelProbe
            $halfDetent = (60 -shl 16) -bor 8
            [DeskCrateBench.Win32]::Post($grid, 0x020a, $halfDetent, $ptr)
            Start-Sleep -Milliseconds 70
            if ([IO.File]::ReadAllText($configPath) -match '(?m)^icon_size\s*=') { throw 'Zoom applied a partial wheel detent.' }
            $zoomStart = $watch.Elapsed.TotalMilliseconds
            [DeskCrateBench.Win32]::Post($grid, 0x020a, $halfDetent, $ptr)
            [void](Wait-Probe { (Compare-Window $grid $pixelProbe) -ne $before } 'zoom raster')
            $measurement.ZoomRasterMs = $watch.Elapsed.TotalMilliseconds - $zoomStart
            [void](Wait-Probe { [IO.File]::ReadAllText($configPath) -match '(?m)^icon_size\s*=\s*32\s*$' } 'one persisted zoom step')
            Start-Sleep -Milliseconds 350
            $plateau = Get-Stats $proc
            Start-Sleep -Milliseconds 700
            $afterPlateau = Get-Stats $proc
            $measurement.ZoomPlateauCpuMs = $afterPlateau.CpuMs - $plateau.CpuMs
            $measurement.ZoomPlateauCpuCycles = $afterPlateau.CpuCycles - $plateau.CpuCycles
        }

        if ($SoakSeconds -gt 0) {
            $soak = $watch.Elapsed.TotalSeconds
            $before = Get-Stats $proc
            $writeBatches = 0
            $markerWrite = $null
            $markerLatency = $null
            $soakMarker = $null
            try {
                do {
                    if (($writeBatches % 3) -eq 0) {
                        [DeskCrateBench.Win32]::Post($grid, 0x020a, (-120 -shl 16), $ptr)
                    }
                    foreach ($folder in $Case.Folders) {
                        [IO.File]::SetLastWriteTimeUtc((Join-Path $folder 'Report 0 sample.txt'), [datetime]::UtcNow)
                    }
                    if ($Case.WindowCount -gt 1) {
                        if ($writeBatches -eq 5) {
                            $soakHash = Compare-Window $gridWindows[1] $pixelProbe
                            $soakMarker = Join-Path $Case.Folders[1] '000-sustained-write-marker'
                            [void][IO.Directory]::CreateDirectory($soakMarker)
                            $markerWrite = $watch.Elapsed.TotalMilliseconds
                        } elseif ($null -ne $markerWrite -and $null -eq $markerLatency -and
                            (Compare-Window $gridWindows[1] $pixelProbe) -ne $soakHash) {
                            $markerLatency = $watch.Elapsed.TotalMilliseconds - $markerWrite
                        }
                    }
                    $writeBatches++
                    Start-Sleep -Milliseconds 80
                    $last = Get-Stats $proc
                } while (($watch.Elapsed.TotalSeconds - $soak) -lt $SoakSeconds)
                if ($null -ne $markerWrite -and $null -eq $markerLatency) { throw 'No refresh was observed during sustained file changes.' }
            } finally {
                if ($soakMarker -and [IO.Directory]::Exists($soakMarker)) {
                    [IO.Directory]::Move($soakMarker, (Join-Path $runDir 'soak-marker'))
                }
            }
            $measurement.SoakStart = $before
            $measurement.SoakEnd = $last
            $measurement.SoakWriteBatches = $writeBatches
            $measurement.SoakMarkerRasterMs = $markerLatency
        }

        if ($RecoveryCycles -gt 0) {
            $drawerConfig = $fixture.Replace("mode = 'desktop'", "mode = 'drawer'")
            $taskbarCreated = [DeskCrateBench.Win32]::Message('TaskbarCreated')
            $measurement.RecoveryStart = Get-Stats $proc
            for ($cycle = 1; $cycle -le $RecoveryCycles; $cycle++) {
                [IO.File]::WriteAllText($configPath, $drawerConfig, $utf8)
                $edge = Wait-Probe {
                    $strip = [DeskCrateBench.Win32]::Windows($proc.Id, 'DeskCrateEdge', $true)
                    if ($strip.Length -eq 1 -and ([DeskCrateBench.Win32]::Windows($proc.Id, 'DeskCrateGrid', $true)).Length -eq 0) {
                        $strip[0]
                    }
                } 'drawer edge with desktop grids removed'
                [DeskCrateBench.Win32]::Post($edge, 0x02a1, 0, 0) # WM_MOUSEHOVER, drawer edge.
                [void](Wait-Probe {
                    $drawer = [DeskCrateBench.Win32]::Windows($proc.Id, 'DeskCrateGrid', $true)
                    $drawer.Length -eq 1 -and ([DeskCrateBench.Win32]::Bounds($drawer[0])).Height -gt [int](400 * $dpiScale)
                } 'visible drawer surface')
                [DeskCrateBench.Win32]::Post($hostWindow, 0x0312, 0, 0) # WM_HOTKEY toggles it closed.
                [void](Wait-Probe { ([DeskCrateBench.Win32]::Windows($proc.Id, 'DeskCrateGrid', $true)).Length -eq 0 } 'drawer hidden')
                [IO.File]::WriteAllText($configPath, $fixture, $utf8)
                [void](Wait-Probe {
                    ([DeskCrateBench.Win32]::Windows($proc.Id, 'DeskCrateGrid', $true)).Length -eq $Case.WindowCount -and
                        ([DeskCrateBench.Win32]::Windows($proc.Id, 'DeskCrateEdge', $false)).Length -eq 0
                } 'desktop grids restored')
                if (($cycle % 10) -eq 0) {
                    [DeskCrateBench.Win32]::Post($hostWindow, $taskbarCreated, 0, 0)
                    [DeskCrateBench.Win32]::Post($hostWindow, 0x0218, 0x12, 0) # WM_POWERBROADCAST/automatic resume.
                    Start-Sleep -Milliseconds 400
                    [void](Wait-Probe {
                        ([DeskCrateBench.Win32]::Windows($proc.Id, 'DeskCrateGrid', $true)).Length -eq $Case.WindowCount
                    } 'grids after simulated Shell and resume notifications')
                }
            }
            $measurement.RecoveryCycles = $RecoveryCycles
            $measurement.RecoveryEnd = Get-Stats $proc
        }

        Start-Sleep -Seconds 5
        $measurement.Final = Get-Stats $proc
        $close = $watch.Elapsed.TotalMilliseconds
        [DeskCrateBench.Win32]::Post($hostWindow, 0x0010, 0, 0)
        if (-not $proc.WaitForExit(4000) -or $proc.ExitCode -ne 0) { throw 'DeskCrate did not exit cleanly.' }
        $measurement.CleanExitMs = $watch.Elapsed.TotalMilliseconds - $close
        if ($TraceCache) { $measurement.ApplicationLog = Join-Path $runDir 'deskcrate.log' }
        [pscustomobject]$measurement
    } finally {
        if (-not $proc.HasExited) {
            if ($hostWindow -ne [IntPtr]::Zero) {
                try { [DeskCrateBench.Win32]::Post($hostWindow, 0x0010, 0, 0) } catch { }
            }
            if (-not $proc.WaitForExit(2000)) { $proc.Kill(); $proc.WaitForExit() }
        }
        $proc.Dispose()
    }
}

try {
    $poll = [DeskCrateBench.PollTimer]::new()
    $work = [DeskCrateBench.Win32]::WorkArea()
    $dpi = [DeskCrateBench.Win32]::GetDpiForSystem()
    $dpiScale = $dpi / 96.0
    $columns = [math]::Floor(($work.Width / $dpiScale - 22) / 328)
    $rows = [math]::Floor(($work.Height / $dpiScale - 22) / 356)
    $sampleX = [int](12 * $dpiScale)
    $sampleY = [int](63 * $dpiScale)
    $pixelProbe = [DeskCrateBench.PixelProbe]::new([int](100 * $dpiScale), [int](74 * $dpiScale))
    $rasterInset = [int](8 * $dpiScale)
    if ($CaptureRaster) {
        $steadyWidth = [int](314 * $dpiScale) - 2 * $rasterInset
        $steadyHeight = [int](342 * $dpiScale) - 2 * $rasterInset
        $steadyProbe = [DeskCrateBench.PixelProbe]::new($steadyWidth, $steadyHeight)
    }
    [void][IO.Directory]::CreateDirectory($temp)
    if (-not $JsonPath) { $JsonPath = Join-Path $temp 'measurements.json' }
    $images = for ($i = 0; $i -lt $Executable.Count; $i++) {
        $file = Get-Item -LiteralPath $Executable[$i]
        $frozen = Join-Path $temp "build-$i.exe"
        [IO.File]::Copy($file.FullName, $frozen)
        [pscustomobject]@{
            Index = $i
            Path = $file.FullName
            FrozenPath = $frozen
            Bytes = (Get-Item -LiteralPath $frozen).Length
            Sha256 = (Get-FileHash -LiteralPath $frozen).Hash
        }
    }
    $cases = foreach ($pattern in $Scenario) {
        if ($pattern -notmatch '^(\d+)x(\d+)$') { throw "Use files x windows syntax without spaces, such as 10000x4, for $pattern." }
        $files = [int]$Matches[1]
        $windows = [int]$Matches[2]
        if ($files -lt 100 -or $windows -lt 1 -or $windows -gt ($columns * $rows)) {
            throw "Scenario $pattern needs at least 100 files per grid and 1 to $($columns * $rows) fitting windows."
        }
        if ($DragDrop -and $windows -lt 2) { throw 'The native drag test needs at least two test grids.' }
        $dirs = @(for ($i = 0; $i -lt $windows; $i++) {
            $folder = Join-Path $temp "$pattern-fixture-$i"
            [DeskCrateBench.Win32]::Seed($folder, $files)
            if ($Thumbnails) { [DeskCrateBench.Win32]::SeedThumbnails($folder) }
            $folder
        })
        [pscustomobject]@{ Name = $pattern; WindowCount = $windows; Folders = $dirs }
    }
    $data = [ordered]@{
        Windows = [Environment]::OSVersion.Version.ToString()
        Cpu = (Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty Name)
        Video = @(Get-CimInstance Win32_VideoController | Select-Object Name, CurrentHorizontalResolution, CurrentVerticalResolution, CurrentRefreshRate)
        SystemDpi = $dpi
        Thumbnails = $Thumbnails.IsPresent
        ApplicationLogging = $TraceCache.IsPresent
        WorkAreaPixels = @($work.Left, $work.Top, $work.Right, $work.Bottom)
        Executables = @($images)
        TemporaryRoot = $temp
        Runs = $runs
    }
    try {
        foreach ($case in $cases) {
            for ($round = 0; $round -lt $Rounds; $round++) {
                for ($i = 0; $i -lt $Executable.Count; $i++) {
                    $index = if (($round % 2) -eq 1) { $Executable.Count - 1 - $i } else { $i }
                    Write-Host "Measuring $($case.Name), round $($round + 1), build $index."
                    $image = @($images)[$index]
                    $runs.Add((Invoke-Run $image $case $round))
                    [IO.File]::WriteAllText([IO.Path]::GetFullPath($JsonPath), ($data | ConvertTo-Json -Depth 8), $utf8)
                }
            }
        }
    } catch {
        $data.Failure = [pscustomobject]@{ Scenario = $case.Name; Round = $round; Variant = $index; Message = $_.Exception.Message }
        throw
    } finally {
        [IO.File]::WriteAllText([IO.Path]::GetFullPath($JsonPath), ($data | ConvertTo-Json -Depth 8), $utf8)
        Write-Host "Raw measurements: $JsonPath"
        Write-Host "Disposable fixtures retained at: $temp"
    }
} finally {
    if ($poll) { $poll.Dispose() }
    if ($pixelProbe) { $pixelProbe.Dispose() }
    if ($steadyProbe) { $steadyProbe.Dispose() }
    [void][DeskCrateBench.Win32]::SetThreadDpiAwarenessContext($previousDpiContext)
}
