param(
    [Parameter(Mandatory=$true)][UInt64]$Build,
    [string]$TargetDir = 'target-v2'
)
$ErrorActionPreference = 'Stop'
Push-Location $PSScriptRoot
$previous = $env:ONEPC_BUILD
try {
    $env:ONEPC_BUILD = "$Build"
    $exe = Join-Path $TargetDir 'release\onepc-plus.exe'
    function Build-OnePcRelease {
        cargo build --offline --locked --release --target-dir $TargetDir
        if ($LASTEXITCODE -ne 0) { throw 'Cargo build failed' }
    }
    if (-not (Test-Path -LiteralPath 'release.pub')) {
        Build-OnePcRelease
        $keygen = Start-Process -FilePath $exe -ArgumentList '--release-keygen' -WindowStyle Hidden -Wait -PassThru
        if ($keygen.ExitCode -ne 0) { throw 'Cannot create or recover owner key. Check Windows account and .release-key.' }
    }
    Build-OnePcRelease
    $sign = Start-Process -FilePath $exe -ArgumentList '--release-sign',$exe -WindowStyle Hidden -Wait -PassThru
    if ($sign.ExitCode -ne 0) { throw 'Signing failed. Check Windows account, .release-key and release.pub.' }
    $manifest = Get-Content -LiteralPath "$exe.sig" -Raw | ConvertFrom-Json
    Write-Host "Signed OnePC Plus $($manifest.version)"
    Get-Item -LiteralPath $exe,"$exe.sig" | Select-Object FullName,Length
} finally {
    $env:ONEPC_BUILD = $previous
    Pop-Location
}
