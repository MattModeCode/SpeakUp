# Run from an x64 Visual Studio developer PowerShell with the WDK component.
param([Parameter(Mandatory)][string]$OutputDirectory)

$ErrorActionPreference = 'Stop'
$destination = [IO.Path]::GetFullPath($OutputDirectory)
$source = $PSScriptRoot
$work = Join-Path ([IO.Path]::GetTempPath()) ("speakup-wdk-" + [guid]::NewGuid())
$revision = 'd49bb7d72f3651952b2b6e4ad28d14fe2247eb69'

function Run([string]$program, [string[]]$arguments) {
    & $program @arguments
    if ($LASTEXITCODE -ne 0) { throw "$program exited with $LASTEXITCODE" }
}

New-Item -ItemType Directory -Path $work | Out-Null
Push-Location $work
try {
    Run git @('init', '-q')
    Run git @('remote', 'add', 'origin', 'https://github.com/microsoft/Windows-driver-samples.git')
    Run git @('sparse-checkout', 'set', 'audio/sysvad')
    Run git @('fetch', '--depth=1', '--filter=blob:none', 'origin', $revision)
    Run git @('checkout', '-q', '--detach', $revision)
    Run git @('apply', "$source/sysvad.patch")
    Copy-Item "$source/feed.h" 'audio/sysvad/EndpointsCommon'
    # StampInf expects Unicode input for the generated driver package.
    Get-Content -LiteralPath "$source/SpeakUpMic.inx" | Set-Content -Encoding Unicode 'audio/sysvad/TabletAudioSample/SpeakUpMic.inx'

    # The sample pins matching SDK and WDK NuGet releases. Only x64 is shipped.
    [xml]$packages = Get-Content -Raw packages.config
    foreach ($package in @($packages.packages.package)) {
        if ($package.id.EndsWith('.arm64')) { $null = $packages.packages.RemoveChild($package) }
    }
    $packages.Save((Join-Path $work 'packages.config'))
    Run nuget @('restore', 'packages.config', '-PackagesDirectory', 'packages', '-NonInteractive',
                '-Source', 'https://api.nuget.org/v3/index.json')
    $driver = 'audio/sysvad/TabletAudioSample'
    $properties = @('/nologo', '/m', '/verbosity:minimal', '/p:Platform=x64',
                    '/p:Configuration=Release', '/p:SignMode=Off', '/p:IntDir=build\',
                    '/p:TargetPlatformVersion=10.0.22000.0')
    Run msbuild (@('audio/sysvad/EndpointsCommon/EndpointsCommon.vcxproj') + $properties)
    Run msbuild (@("$driver/TabletAudioSample.vcxproj", '/p:TargetName=SpeakUpMic') + $properties)

    # Generate the unsigned submission catalogue from just the driver files.
    $packageDir = New-Item -ItemType Directory (Join-Path $work 'submission')
    Copy-Item "$driver/build/SpeakUpMic.sys","$driver/build/SpeakUpMic.inf" $packageDir
    $inf2cat = Get-ChildItem packages -Recurse -Filter Inf2Cat.exe |
        Where-Object { $_.FullName -match '\\(x86|x64)\\' } | Select-Object -First 1
    if (!$inf2cat) { throw 'Inf2Cat was not found in the restored SDK and WDK.' }
    Run $inf2cat.FullName @("/driver:$($packageDir.FullName)", '/os:10_X64', '/uselocaltime')
    if (!(Test-Path "$packageDir/SpeakUpMic.cat")) { throw 'The driver catalogue was not generated.' }

    Run cl @('/nologo', '/std:c++17', '/EHsc', '/W4', '/WX', '/MT', '/DUNICODE', '/D_UNICODE',
             "$source/setup.cpp", '/Fe:SpeakUpMicSetup.exe', '/link', 'setupapi.lib', 'newdev.lib',
             '/MANIFEST:EMBED', "/MANIFESTUAC:level='requireAdministrator' uiAccess='false'")
    New-Item -ItemType Directory -Force $destination | Out-Null
    Copy-Item "$packageDir/*", 'SpeakUpMicSetup.exe', "$source/LICENSE.sysvad" $destination -Force
}
finally {
    Pop-Location
    Remove-Item -LiteralPath $work -Recurse -Force
}
