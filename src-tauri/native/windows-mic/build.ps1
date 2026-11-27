# Run from an x64 Visual Studio developer PowerShell with the WDK component.
# -TestSign signs with a throwaway certificate. Windows loads the result only in
# test mode, after the user trusts the exported SpeakUpTest.cer.
param([Parameter(Mandatory)][string]$OutputDirectory, [switch]$TestSign)

$ErrorActionPreference = 'Stop'
$destination = [IO.Path]::GetFullPath($OutputDirectory)
$source = $PSScriptRoot
$work = Join-Path ([IO.Path]::GetTempPath()) ("speakup-wdk-" + [guid]::NewGuid())
$revision = 'd49bb7d72f3651952b2b6e4ad28d14fe2247eb69'

function Run([string]$program, [string[]]$arguments) {
    & $program @arguments
    if ($LASTEXITCODE -ne 0) { throw "$program exited with $LASTEXITCODE" }
}

# Fails unless every MicrophoneFeed method sits in a non-paged .text section.
function Assert-FeedNonPaged([string]$map) {
    $lines = Get-Content -LiteralPath $map
    $ranges = foreach ($line in $lines) {
        if ($line -match '^\s*([0-9a-f]{4}):([0-9a-f]{8})\s+([0-9a-f]{8})H\s+(\S+)\s+\S+\s*$') {
            [pscustomobject]@{ Section = $Matches[1]; Start = [Convert]::ToInt64($Matches[2], 16)
                Length = [Convert]::ToInt64($Matches[3], 16); Name = $Matches[4] }
        }
    }
    $found = @{}
    foreach ($line in $lines) {
        if ($line -match '^\s*([0-9a-f]{4}):([0-9a-f]{8})\s+\?(clear|write|read)@MicrophoneFeed@@') {
            $section = $Matches[1]; $offset = [Convert]::ToInt64($Matches[2], 16); $method = $Matches[3]
            $range = $ranges | Where-Object {
                $_.Section -eq $section -and $offset -ge $_.Start -and $offset -lt $_.Start + $_.Length
            } | Select-Object -First 1
            if (!$range -or $range.Name -notlike '.text*') {
                throw "MicrophoneFeed::$method is in '$($range.Name)', not non-paged .text."
            }
            Write-Host "MicrophoneFeed::$method is in $($range.Name)"
            $found[$method] = $true
        }
    }
    if ($found.Count -ne 3) {
        $lines | Select-String 'MicrophoneFeed' | ForEach-Object { Write-Host $_.Line }
        throw "Expected 3 MicrophoneFeed methods in the linker map, found $($found.Count)."
    }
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
    # Leave TargetPlatformVersion alone: it must match the WDK pinned in packages.config.
    $properties = @('/nologo', '/m', '/verbosity:minimal', '/p:Platform=x64',
                    '/p:Configuration=Release', '/p:SignMode=Off', '/p:IntDir=build\')
    Run msbuild (@('audio/sysvad/EndpointsCommon/EndpointsCommon.vcxproj') + $properties)
    # link.exe reads extra options from LINK. The map shows where code landed.
    $map = Join-Path $work 'SpeakUpMic.map'
    $env:LINK = "/MAP:$map"
    try {
        Run msbuild (@("$driver/TabletAudioSample.vcxproj", '/p:TargetName=SpeakUpMic') + $properties)
    }
    finally { Remove-Item Env:LINK }
    Assert-FeedNonPaged $map

    # Sign the driver before cataloguing it, from just the driver files.
    $packageDir = New-Item -ItemType Directory (Join-Path $work 'submission')
    Copy-Item "$driver/build/SpeakUpMic.sys","$driver/build/SpeakUpMic.inf" $packageDir
    $inf2cat = Get-ChildItem packages -Recurse -Filter Inf2Cat.exe |
        Where-Object { $_.FullName -match '\\(x86|x64)\\' } | Select-Object -First 1
    if (!$inf2cat) { throw 'Inf2Cat was not found in the restored SDK and WDK.' }
    if ($TestSign) {
        # The key cannot be exported and is deleted below, so trusting the
        # certificate only trusts files signed during this one build.
        $certificate = New-SelfSignedCertificate -Type CodeSigningCert `
            -Subject "CN=SpeakUp Test Signing $(Get-Date -Format yyyyMMdd-HHmmss)" `
            -CertStoreLocation Cert:\CurrentUser\My -KeyExportPolicy NonExportable `
            -HashAlgorithm SHA256 -NotAfter (Get-Date).AddYears(2)
        $sign = @('sign', '/fd', 'SHA256', '/s', 'My', '/sha1', $certificate.Thumbprint)
        Run signtool ($sign + "$packageDir/SpeakUpMic.sys")
    }
    Run $inf2cat.FullName @("/driver:$($packageDir.FullName)", '/os:10_X64', '/uselocaltime')
    if (!(Test-Path "$packageDir/SpeakUpMic.cat")) { throw 'The driver catalogue was not generated.' }
    if ($TestSign) {
        Run signtool ($sign + "$packageDir/SpeakUpMic.cat")
        $null = Export-Certificate -Cert $certificate -FilePath "$packageDir/SpeakUpTest.cer"
    }

    Run cl @('/nologo', '/std:c++17', '/EHsc', '/W4', '/WX', '/MT', '/DUNICODE', '/D_UNICODE',
             "$source/setup.cpp", '/Fe:SpeakUpMicSetup.exe', '/link', 'setupapi.lib', 'newdev.lib',
             'user32.lib', '/MANIFEST:EMBED', "/MANIFESTUAC:level='requireAdministrator' uiAccess='false'")
    New-Item -ItemType Directory -Force $destination | Out-Null
    Copy-Item "$packageDir/*", 'SpeakUpMicSetup.exe', "$source/LICENSE.sysvad" $destination -Force

    $expected = @('SpeakUpMic.sys', 'SpeakUpMic.inf', 'SpeakUpMic.cat', 'SpeakUpMicSetup.exe')
    if ($TestSign) { $expected += 'SpeakUpTest.cer' }
    foreach ($name in $expected) {
        if ((Get-Item -LiteralPath "$destination/$name").Length -eq 0) { throw "$name is empty." }
    }
    if ($TestSign) {
        foreach ($name in 'SpeakUpMic.sys', 'SpeakUpMic.cat') {
            $signer = (Get-AuthenticodeSignature "$destination/$name").SignerCertificate
            if (!$signer -or $signer.Thumbprint -ne $certificate.Thumbprint) {
                throw "$name is not signed by the test certificate."
            }
        }
    }
    Write-Host "Driver package ready: $($expected -join ', ')"
}
finally {
    if ($certificate) { Remove-Item "Cert:\CurrentUser\My\$($certificate.Thumbprint)" -DeleteKey }
    Pop-Location
    Remove-Item -LiteralPath $work -Recurse -Force
}
