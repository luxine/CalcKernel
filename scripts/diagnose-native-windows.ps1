# A native assertion can end the process before the parallel harness names the
# failing test. Replay each case in a new process, preserving the first failure.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

$build = & cargo test --locked --all-features --test native --no-run --message-format=json
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$executables = @(
    foreach ($line in $build) {
        $item = ConvertFrom-Json -InputObject $line
        if ($item.reason -eq 'compiler-artifact' -and $item.target.name -eq 'native' -and
            $item.profile.test -and $item.executable) {
            $item.executable
        }
    }
)
if ($executables.Count -ne 1) { throw 'Expected one Native test executable from Cargo.' }
$exe = $executables[0]
$listing = & $exe --list
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$cases = @(
    foreach ($line in $listing) {
        if ($line -match '^(.+): test$') { $Matches[1] }
    }
)
if (!$cases.Count) { throw 'No Native test cases found.' }

$cdb = Get-Command cdb.exe -CommandType Application -ErrorAction SilentlyContinue
$lldb = Get-Command lldb.exe -CommandType Application -ErrorAction SilentlyContinue
$firstFailure = 0
foreach ($case in $cases) {
    Write-Host "Replaying $case"
    $arguments = @('--exact', $case, '--test-threads=1', '--nocapture')
    & $exe @arguments
    $status = $LASTEXITCODE
    Write-Host "$case exited with code $status"
    if ($status -eq 0) { continue }
    if ($firstFailure -eq 0) { $firstFailure = $status }

    # An installed debugger can provide a native stack for a failing case.
    if ($cdb) {
        & $cdb.Source -G -c 'g; kb; q' $exe @arguments
    } elseif ($lldb) {
        & $lldb.Source --batch -o run -k 'thread backtrace all' -- $exe @arguments
    }
}
exit $firstFailure
