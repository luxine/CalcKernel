# Set up the same MSVC toolchain for the CI and distribution builds.
$ErrorActionPreference = 'Stop'
if ($env:RUNNER_OS -ne 'Windows' -or $env:RUNNER_ARCH -ne 'ARM64' -or
    !$env:GITHUB_OUTPUT) {
    throw 'This step requires a Windows ARM64 Actions runner.'
}

$toolset = '14.44.35207'
$installer = Join-Path ([Environment]::GetEnvironmentVariable('ProgramFiles(x86)')) 'Microsoft Visual Studio/Installer'
$components = @(
    'Microsoft.VisualStudio.Component.VC.Tools.x86.x64',
    'Microsoft.VisualStudio.Component.VC.Tools.ARM64'
)
$instance = & (Join-Path $installer 'vswhere.exe') -latest -products '*' -requires $components -property installationPath
if ($LASTEXITCODE -ne 0 -or !$instance) { throw 'Windows ARM64 C++ tools unavailable' }
$tools = Join-Path $instance "VC/Tools/MSVC/$toolset"
$programs = Join-Path $tools 'bin/HostARM64/arm64'
foreach ($program in 'cl.exe', 'link.exe', 'lib.exe') {
    if (!(Test-Path -LiteralPath (Join-Path $programs $program) -PathType Leaf)) {
        throw "Missing MSVC $toolset native ARM64 tool: $program"
    }
}

# LLVM's DIA reader needs ATL from the same toolset as the C++ compiler.
$atl = Join-Path $tools 'atlmfc'
function Test-AtlComponents {
    (Test-Path -LiteralPath (Join-Path $atl 'include/atlbase.h') -PathType Leaf) -and
        (Test-Path -LiteralPath (Join-Path $atl 'lib/arm64/atls.lib') -PathType Leaf)
}
if (!(Test-AtlComponents)) {
    if ($env:CKC_RUNNER_ENVIRONMENT -ne 'github-hosted') {
        throw "Install MSVC $toolset ATL headers and ARM64 libraries on this runner."
    }
    Write-Host "Installing MSVC $toolset ATL for Windows ARM64"
    $modify = @(
        'modify', '--installPath', ('"{0}"' -f $instance),
        '--add', 'Microsoft.VisualStudio.Component.VC.14.44.17.14.ATL',
        '--add', 'Microsoft.VisualStudio.Component.VC.14.44.17.14.ATL.ARM64',
        '--quiet', '--norestart'
    )
    $setup = Start-Process -FilePath (Join-Path $installer 'setup.exe') -ArgumentList $modify -Wait -PassThru
    if ($setup.ExitCode -notin @(0, 3010)) { throw "Visual Studio ATL setup failed with code $($setup.ExitCode)" }
}
if (!(Test-AtlComponents)) { throw 'Required v143 ATL headers and ARM64 library are missing' }
Write-Host "Verified ATL headers and ARM64 library for MSVC $toolset"

# Only the two Windows bootstrap steps consume these outputs. Downstream
# Cargo, tests and packaging keep their own toolchain environment.
$recipe = (Get-FileHash -Algorithm SHA256 -LiteralPath $PSCommandPath).Hash.ToLowerInvariant()
"toolset=$toolset" >> $env:GITHUB_OUTPUT
"program-path=$programs" >> $env:GITHUB_OUTPUT
"cache-suffix=-msvc-$toolset-cmake-hostarm64-$recipe" >> $env:GITHUB_OUTPUT
