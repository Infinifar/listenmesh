param(
    [Parameter(Mandatory)][string]$ExpectedRevision,
    [Parameter(Mandatory)][string]$OutputDirectory
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$env:RUST_BACKTRACE = '1'
$env:LMP_BLESS = $null

$manifest = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'manifest.json') -Raw -Encoding UTF8 | ConvertFrom-Json
if ($manifest.revision -cne $ExpectedRevision -or $manifest.suites.Count -eq 0) {
    throw 'The Windows test bundle does not contain suites from the expected revision'
}
foreach ($entry in $manifest.files.PSObject.Properties) {
    $path = Join-Path $PSScriptRoot $entry.Name
    if ((Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash -ne $entry.Value) {
        throw "SHA-256 mismatch for $($entry.Name)"
    }
}

$output = (New-Item -ItemType Directory -Path $OutputDirectory).FullName
Write-Output "Windows $([Environment]::OSVersion.Version), revision $($manifest.revision)"
$results = foreach ($suite in $manifest.suites) {
    $name = [IO.Path]::GetFileName($suite.executable)
    Write-Output "Running $name" | Out-Host
    $settings = [Diagnostics.ProcessStartInfo]::new()
    $settings.FileName = Join-Path $PSScriptRoot $suite.executable
    $settings.WorkingDirectory = Join-Path $PSScriptRoot $suite.working_directory
    $settings.EnvironmentVariables['CARGO_MANIFEST_DIR'] = $settings.WorkingDirectory
    $settings.Arguments = '--test-threads=2 --color never'
    $settings.UseShellExecute = $false
    $settings.CreateNoWindow = $true
    $settings.RedirectStandardOutput = $true
    $settings.RedirectStandardError = $true
    $process = [Diagnostics.Process]::Start($settings)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if ($process.WaitForExit(120000)) {
            $status = $process.ExitCode
        } else {
            taskkill.exe /PID $process.Id /T /F | Out-Null
            if (-not $process.WaitForExit(5000)) { throw "Unable to stop timed-out $name" }
            $status = 124
        }
        $text = $stdout.GetAwaiter().GetResult()
        [IO.File]::WriteAllText((Join-Path $output "$name.stdout.log"), $text)
        [IO.File]::WriteAllText((Join-Path $output "$name.stderr.log"), $stderr.GetAwaiter().GetResult())
    } finally {
        $process.Dispose()
    }

    $summary = [regex]::Match($text, '(?m)^test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;')
    if (-not $summary.Success -and $status -eq 0) { $status = 1 }
    Write-Output "Exit $status $($summary.Value)" | Out-Host
    [pscustomobject]@{
        executable = $name
        exit_code = $status
        passed = [int]$summary.Groups[1].Value
        failed = [int]$summary.Groups[2].Value
        ignored = [int]$summary.Groups[3].Value
    }
}

$passed = ($results | Measure-Object -Property passed -Sum).Sum
[pscustomobject]@{
    revision = $manifest.revision
    windows_version = [Environment]::OSVersion.Version.ToString()
    passed = $passed
    suites = @($results)
} | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $output 'summary.json') -Encoding UTF8
Write-Output "$passed Windows tests passed across $(@($results).Count) executables"
if (!$passed -or @($results | Where-Object { $_.exit_code -ne 0 -or $_.failed -ne 0 }).Count) { exit 1 }
