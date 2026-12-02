[CmdletBinding()]
param(
    [Parameter(Position = 0)]
    [string]$RunFolder,
    [string]$ProcessExitCode
)

$ErrorActionPreference = 'Stop'

if ($RunFolder) {
    $folder = Get-Item -LiteralPath $RunFolder
} else {
    $vcstoreHome = if ($env:VCSTORE_HOME) { $env:VCSTORE_HOME } else { Join-Path $env:LOCALAPPDATA 'vcstore' }
    $folder = Get-ChildItem -LiteralPath (Join-Path $vcstoreHome 'runs') -Directory |
        Sort-Object LastWriteTime -Descending |
        Select-Object -First 1
}

if (-not $folder -or -not (Test-Path -LiteralPath (Join-Path $folder.FullName 'vcstore.log'))) {
    throw 'No VCStore run log was found. Pass the run folder as the first argument.'
}

function Get-Count([string]$Text, [string]$Pattern) {
    if (-not $Text) { return 0 }
    $match = [regex]::Match($Text, $Pattern)
    if ($match.Success) { return [int64]$match.Groups[1].Value }
    return 0
}

$settingsPath = Join-Path $folder.FullName 'settings.txt'
$settings = if (Test-Path -LiteralPath $settingsPath) { Get-Content -LiteralPath $settingsPath } else { @() }
$ringSetting = $settings | Where-Object { $_ -match '^VCSTORE_DESCRIPTOR_TABLE_RING=' } | Select-Object -Last 1
$ringMode = if ($ringSetting -match '=1$') { 'on' } elseif ($ringSetting -match '=0$') { 'off' } else { 'unset (off)' }
$captureSetting = $settings | Where-Object { $_ -match '^VCSTORE_CAPTURE_EVERY_S=' } | Select-Object -Last 1
$captureInterval = if ($captureSetting) { $captureSetting.Split('=', 2)[1] } else { 'off' }
$memCheckSetting = $settings | Where-Object { $_ -match '^VCSTORE_MEM_CHECK_EVERY=' } | Select-Object -Last 1
$memCheck = if ($memCheckSetting) { $memCheckSetting.Split('=', 2)[1] } else { 'off' }
$commandLine = $settings | Where-Object { $_.StartsWith('command line:') } | Select-Object -Last 1
$console = if ($commandLine -match '(^|\s)--series-s(\s|$)') { 'Series S' } else { 'Series X' }

$logPath = Join-Path $folder.FullName 'vcstore.log'
$log = Get-Content -LiteralPath $logPath
$encoded = $log | Where-Object { $_ -match 'encoded: recorded' } | Select-Object -Last 1
$descriptors = $log | Where-Object { $_ -match 'desc: heaps' } | Select-Object -Last 1
$backend = $log | Where-Object { $_ -match 'BackendCounters' } | Select-Object -Last 1

$recorded = Get-Count $encoded 'encoded: recorded (\d+)'
$draws = Get-Count $encoded 'draws (\d+)'
$dispatches = Get-Count $encoded 'dispatches (\d+)'
$skipped = Get-Count $encoded 'skipped (\d+)'
$damaged = Get-Count $encoded 'damaged (\d+)'
$outdirectDraws = Get-Count $encoded 'draw missing: a descriptor table outside the direct region of the title''s view heap: (\d+)'
$outdirectDispatches = Get-Count $encoded 'dispatch missing: a descriptor table outside the direct region of the title''s view heap: (\d+)'
$oneViewSkips = Get-Count $encoded 'draw missing: a one-view table for a root view[^:]*: (\d+)'
$unboundedDraws = Get-Count $encoded 'draw unsupported: an unbounded or unknown descriptor table: (\d+)'
$unboundedDispatches = Get-Count $encoded 'dispatch unsupported: an unbounded or unknown descriptor table: (\d+)'
$ringFullSkips = Get-Count $encoded 'room in the host heap''s ring for a table[^:]*: (\d+)'
$ringTables = Get-Count $descriptors 'ring: tables (\d+)'
$tablesMade = Get-Count $descriptors 'ring: tables \d+ \(made (\d+)'
$tablesReused = Get-Count $descriptors 'ring: tables \d+ \(made \d+, reused (\d+)'
$oneViewTables = Get-Count $descriptors 'one-view (\d+)'
$oneViewMade = Get-Count $descriptors 'one-view \d+ \(made (\d+)'
$oneViewReused = Get-Count $descriptors 'one-view \d+ \(made \d+, reused (\d+)'
$ringSlots = Get-Count $descriptors 'slots used (\d+) of'
$ringCapacity = Get-Count $descriptors 'slots used \d+ of (\d+)'
$ringWraps = Get-Count $descriptors 'wraps (\d+)'
$ringFull = Get-Count $descriptors 'full (\d+)'
$ringHeld = Get-Count $descriptors 'full \d+ \(held (\d+)'
$pastEnd = Get-Count $descriptors 'entries past the heap (\d+)'
$outside = Get-Count $descriptors 'outside the heaps (\d+)'
$noView = Get-Count $descriptors 'no view (\d+)'
$beyondDirect = Get-Count $descriptors 'beyond direct (\d+)'
$presents = Get-Count $backend 'presents: (\d+)'
$backendErrors = Get-Count $backend 'errors: (\d+)'

$result = 'not recorded'
$resultPath = Join-Path $folder.FullName 'result.txt'
if (Test-Path -LiteralPath $resultPath) {
    $resultText = Get-Content -LiteralPath $resultPath -Raw
    $exitCode = [regex]::Match($resultText, 'title exited with (\d+)')
    if ($exitCode.Success) {
        $result = "title exit code $($exitCode.Groups[1].Value)"
    } elseif ($resultText -match 'stopped:') {
        $result = 'stopped (details omitted)'
    }
}
if ($ProcessExitCode -match '^(0x[0-9A-Fa-f]{8}|[0-9]+)$') {
    $result = "process exit code $ProcessExitCode"
}

$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty Name
$ramBytes = (Get-CimInstance Win32_PhysicalMemory | Measure-Object -Property Capacity -Sum).Sum
$ram = if ($null -ne $ramBytes) { [math]::Round($ramBytes / 1GB, 1) } else { 'unknown' }
$gpus = @(Get-CimInstance Win32_VideoController |
    Where-Object { $_.Name -match 'NVIDIA|AMD|Radeon|Intel' } |
    ForEach-Object { "$($_.Name) (driver $($_.DriverVersion))" })
$gpu = if ($gpus.Count) { $gpus -join '; ' } else { 'not detected' }
$duration = [int]((Get-Item -LiteralPath $logPath).LastWriteTime - $folder.CreationTime).TotalSeconds

$report = @(
    'VCStore descriptor-table test report (sanitized)'
    "Run folder: $($folder.Name)"
    "Duration: about $duration seconds"
    "Console mode: $console"
    "Ring relocation: $ringMode"
    "Capture interval: $captureInterval seconds"
    "Memory check interval: $memCheck"
    "Hardware: $cpu; RAM $ram GB; GPU $gpu"
    "Outcome: $result"
    "Last cumulative encoder summary: recorded $recorded (draws $draws, dispatches $dispatches), skipped $skipped, damaged $damaged"
    "Table skips: out-of-direct draws $outdirectDraws, out-of-direct dispatches $outdirectDispatches, one-view root tables $oneViewSkips, unknown/unbounded draws $unboundedDraws, unknown/unbounded dispatches $unboundedDispatches, ring-full $ringFullSkips"
    "Descriptor ring: tables $ringTables (made $tablesMade, reused $tablesReused), one-view $oneViewTables (made $oneViewMade, reused $oneViewReused), slots $ringSlots of $ringCapacity, wraps $ringWraps, full $ringFull (held $ringHeld), past-end entries $pastEnd, outside heaps $outside, unavailable views $noView, beyond-direct views $beyondDirect"
    "Backend summary: presents $presents, errors $backendErrors"
    'This report omits title paths/names, descriptor addresses, exception details, raw logs and captures.'
) -join [Environment]::NewLine

$reportPath = Join-Path $folder.FullName 'descriptor-ring-report.txt'
[IO.File]::WriteAllText($reportPath, $report + [Environment]::NewLine, [Text.UTF8Encoding]::new($false))
$report
"Saved sanitized report in the run folder."
