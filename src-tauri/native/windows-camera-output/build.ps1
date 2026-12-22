param([Parameter(Mandatory)][string]$OutputDirectory)
$ErrorActionPreference = 'Stop'
if ($env:VSCMD_ARG_TGT_ARCH -ne 'x64') { throw 'Run in a Visual Studio x64 developer shell.' }
$output = [IO.Path]::GetFullPath($OutputDirectory)
$work = Join-Path ([IO.Path]::GetTempPath()) ('speakup-camera-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
Push-Location $work
try {
    # Pin Microsoft's MIT-licensed virtual camera COM implementation. Only
    # build the media source, not the sample capture app or its installer.
    $revision = '626f8b19c5f367602f2e89c6b314573d3776c9df'
    git init --quiet
    if ($LASTEXITCODE) { throw 'Cannot initialise camera build.' }
    git -c core.autocrlf=false fetch --quiet --depth=1 https://github.com/microsoft/Windows-Camera.git $revision
    if ($LASTEXITCODE) { throw 'Cannot fetch Windows-Camera.' }
    $solution = 'Samples/VirtualCamera'
    $project = "$solution/VirtualCameraMediaSource"
    git -c core.autocrlf=false checkout $revision -- $project
    if ($LASTEXITCODE) { throw 'Cannot check out the media source.' }
    git apply --unidiff-zero --ignore-space-change "--directory=$project" "$PSScriptRoot/source.patch"
    if ($LASTEXITCODE) { throw 'Cannot apply SpeakUp media source changes.' }
    Copy-Item "$PSScriptRoot/SimpleFrameGenerator.h","$PSScriptRoot/channel.h" -Destination $project
    Set-Content "$project/SimpleFrameGenerator.cpp" '#include "pch.h"' -Encoding ascii
    nuget restore "$project/packages.config" -PackagesDirectory "$solution/packages" -Source https://api.nuget.org/v3/index.json -NonInteractive
    if ($LASTEXITCODE) { throw 'Cannot restore media source packages.' }
    # Pass trailing separators as forward slashes to avoid quoted-backslash handling.
    $toolset = if ($env:VisualStudioVersion -like '18.*') { 'v145' } else { 'v143' }
    msbuild "$project/VirtualCameraMediaSource.vcxproj" "/p:PlatformToolset=$toolset" /nologo /verbosity:minimal /p:Configuration=Release /p:Platform=x64 "/p:SolutionDir=$work/$solution/" "/p:OutDir=$work/bin/"
    if ($LASTEXITCODE) { throw 'Cannot build SpeakUp Camera media source.' }

    dumpbin /nologo /dependents bin/VirtualCameraMediaSource.dll
    if ($LASTEXITCODE) { throw 'Cannot inspect camera DLL dependencies.' }
    Copy-Item "$PSScriptRoot/Microsoft-LICENSE.txt" .
    Set-Content setup.rc @('101 RCDATA "bin\\VirtualCameraMediaSource.dll"', '102 RCDATA "Microsoft-LICENSE.txt"') -Encoding ascii
    rc /nologo setup.rc
    if ($LASTEXITCODE) { throw 'Cannot embed media source.' }
    cl /nologo /std:c++17 /EHsc /O2 /MT /DUNICODE /D_UNICODE "$PSScriptRoot/setup.cpp" setup.res /Fe:SpeakUpCameraSetup.exe /link /SUBSYSTEM:WINDOWS /MANIFEST:EMBED /DEPENDENTLOADFLAG:0x800 advapi32.lib ole32.lib shell32.lib uuid.lib mfplat.lib mfuuid.lib mfsensorgroup.lib
    if ($LASTEXITCODE) { throw 'Cannot build camera setup.' }
    New-Item -ItemType Directory -Force -Path $output | Out-Null
    Copy-Item SpeakUpCameraSetup.exe -Destination $output
} finally {
    Pop-Location
    Remove-Item -LiteralPath $work -Recurse -Force
}
