param([switch]$Offline, [switch]$Helper)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$previousMeta = $env:QGENIE_DEBUG_HELPER_META
$env:QGENIE_DEBUG_HELPER_META = $null
Push-Location $root
try {
    $argsBuild = @()
    if ($Offline) { $argsBuild += '--offline' }
    if (-not (Test-Path 'runtime/node/node.exe')) {
        if ($Offline -and -not (Get-Command node -ErrorAction SilentlyContinue)) { throw 'Missing Node.js' }
        & "$PSScriptRoot/prepare-node.ps1"
    }
    if ($Helper -or -not (Test-Path 'runtime/helper.apk')) {
        Push-Location helper
        try {
            & .\gradlew.bat :app:assembleDebug @argsBuild
            if ($LASTEXITCODE) { throw 'Helper build failed' }
        } finally { Pop-Location }
        Copy-Item -LiteralPath 'helper/app/build/outputs/apk/debug/app-debug.apk' -Destination 'runtime/helper.apk' -Force
    }
    $meta = 'helper/app/build/outputs/apk/debug/output-metadata.json'
    if ((Test-Path $meta) -and (Test-Path 'helper/app/build/outputs/apk/debug/app-debug.apk')) {
        $hash = (Get-FileHash 'runtime/helper.apk').Hash
        if ($hash -eq (Get-FileHash 'helper/app/build/outputs/apk/debug/app-debug.apk').Hash) {
            $info = Get-Content $meta -Raw | ConvertFrom-Json
            if ($info.applicationId -ne 'com.qgenie.helper') { throw 'Unexpected helper package' }
            $v = $info.elements[0]
            $release = [ordered]@{code=$v.versionCode;name=$v.versionName;sha256=$hash} | ConvertTo-Json -Compress
            $file = 'runtime/helper-debug.json'
            if (!(Test-Path $file) -or (Get-Content $file -Raw).Trim() -ne $release) {
                Set-Content $file $release -Encoding ascii
            }
            $env:QGENIE_DEBUG_HELPER_META = (Resolve-Path $file).Path
        }
    }
    Push-Location src-tauri
    try {
        & cargo build --locked --bin qgenie @argsBuild
        if ($LASTEXITCODE) { throw 'Cargo build failed' }
    } finally { Pop-Location }
    New-Item -ItemType Directory -Force debug | Out-Null
    $source = 'src-tauri/target/debug/qgenie.exe'
    $dest = 'Qgenie-debug.exe'
    Copy-Item -LiteralPath $source -Destination $dest -Force
    if (Test-Path 'src-tauri/target/debug/qgenie.pdb') {
        Copy-Item -LiteralPath 'src-tauri/target/debug/qgenie.pdb' -Destination 'debug/Qgenie-debug.pdb' -Force
    }
    $checks = Get-FileHash -LiteralPath $source,$dest -Algorithm MD5
    if ($checks[0].Hash -ne $checks[1].Hash) { throw 'Executable verification failed' }
    $checks | Format-Table -AutoSize
} finally { $env:QGENIE_DEBUG_HELPER_META = $previousMeta; Pop-Location }
