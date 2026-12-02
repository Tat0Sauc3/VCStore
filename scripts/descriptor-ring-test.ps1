[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$TitlePath,
    [ValidateSet('off', 'on')]
    [string]$Ring = 'off',
    [switch]$SeriesS,
    [int]$CaptureEverySeconds = 0,
    [string]$RunsRoot
)

$ErrorActionPreference = 'Stop'
$vcstore = Join-Path $PSScriptRoot '..\target\release\vcstore.exe'
if (-not (Test-Path -LiteralPath $vcstore)) {
    throw 'Build the release executable first: cargo build --release -p vcstore --locked'
}
if (-not (Test-Path -LiteralPath $TitlePath)) {
    throw 'The supplied external executable or folder was not found.'
}

$oldRing = $env:VCSTORE_DESCRIPTOR_TABLE_RING
$oldCapture = $env:VCSTORE_CAPTURE_EVERY_S
try {
    $env:VCSTORE_DESCRIPTOR_TABLE_RING = if ($Ring -eq 'on') { '1' } else { '0' }
    if ($CaptureEverySeconds -gt 0) {
        $env:VCSTORE_CAPTURE_EVERY_S = [string]$CaptureEverySeconds
    } else {
        Remove-Item Env:VCSTORE_CAPTURE_EVERY_S -ErrorAction SilentlyContinue
    }

    $arguments = 'run'
    if ($SeriesS) { $arguments += ' --series-s' }
    $arguments += ' --unimplemented trap "' + $TitlePath + '"'
    $started = Get-Date
    $process = Start-Process -FilePath $vcstore -ArgumentList $arguments -PassThru
    Write-Host "VCStore run started with descriptor ring $Ring. Press A at the menu, observe the run, then close the VCStore window to finish."
    $process.WaitForExit()
    $exitCode = '0x{0:X8}' -f ($process.ExitCode -band 0xffffffff)

    if ($RunsRoot) {
        $root = $RunsRoot
    } elseif ($env:VCSTORE_HOME) {
        $root = Join-Path $env:VCSTORE_HOME 'runs'
    } else {
        $root = Join-Path $env:LOCALAPPDATA 'vcstore\runs'
    }
    $run = Get-ChildItem -LiteralPath $root -Directory |
        Where-Object { $_.CreationTime -ge $started.AddSeconds(-2) } |
        Sort-Object CreationTime -Descending |
        Select-Object -First 1
    if (-not $run) {
        throw 'The run ended, but its external run folder was not found.'
    }

    $report = Join-Path $PSScriptRoot 'descriptor-ring-report.ps1'
    & $report -RunFolder $run.FullName -ProcessExitCode $exitCode
} finally {
    if ($null -eq $oldRing) {
        Remove-Item Env:VCSTORE_DESCRIPTOR_TABLE_RING -ErrorAction SilentlyContinue
    } else {
        $env:VCSTORE_DESCRIPTOR_TABLE_RING = $oldRing
    }
    if ($null -eq $oldCapture) {
        Remove-Item Env:VCSTORE_CAPTURE_EVERY_S -ErrorAction SilentlyContinue
    } else {
        $env:VCSTORE_CAPTURE_EVERY_S = $oldCapture
    }
}
