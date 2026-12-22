# Exercise the exact installer payload without touching the real installation.
param([string]$Dist = 'dist')
$ErrorActionPreference = 'Stop'
$Dist = (Resolve-Path -LiteralPath $Dist).Path
$token = [guid]::NewGuid().ToString()
$key = "Software\QgenieSetupTest-$token"
$work = New-Item -ItemType Directory -Path (Join-Path $env:TEMP "QgenieSetupTest-$token")
$root = Join-Path $work.FullName 'Local Programs\Qgenie'
$link = Join-Path $work.FullName 'Qgenie.lnk'
function Invoke-Payload([string]$file) {
    $asm = [Reflection.Assembly]::Load([IO.File]::ReadAllBytes($file))
    $method = $asm.GetType('Setup').GetMethod('Apply',[Reflection.BindingFlags]'Static,NonPublic')
    $method.Invoke($null,[string[]]@($root,$link,$key))
}
try {
    $setup = Join-Path $Dist 'Qgenie-setup-x64.exe'
    # A directory in place of a file forces a failure after several successful moves.
    New-Item -ItemType Directory -Path "$root/runtime/node/node.exe" | Out-Null
    $failed = $false
    try { Invoke-Payload $setup } catch { $failed = $true }
    if (!$failed -or (Test-Path "$root/Qgenie.exe") -or (Test-Path "HKCU:\$key")) { throw 'Partial first install' }
    Remove-Item -LiteralPath "$root/runtime/node/node.exe"
    Invoke-Payload $setup
    if (!(Test-Path $link) -or !(Test-Path "HKCU:\$key")) { throw 'Missing installation registration' }
    $data = @('data/config','plugins/demo','instances/device','images/x64','developer')
    foreach ($dir in $data) {
        New-Item -ItemType Directory -Path "$root/$dir" | Out-Null
        [IO.File]::WriteAllText("$root/$dir/keep",$token)
    }
    [IO.File]::WriteAllText("$root/LICENSE",'old')
    $lock = [IO.File]::Open("$root/runtime/node/node.exe",'Open','Read','None')
    $failed = $false
    try { Invoke-Payload $setup } catch { $failed = $true } finally { $lock.Dispose() }
    if (!$failed -or [IO.File]::ReadAllText("$root/LICENSE") -ne 'old') { throw 'Rollback failed' }
    Invoke-Payload $setup
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [IO.Compression.ZipFile]::OpenRead("$Dist/Qgenie-windows-x64.zip")
    try {
        foreach ($entry in $zip.Entries) {
            $stream = $entry.Open()
            try {
                if ((Get-FileHash -InputStream $stream).Hash -ne (Get-FileHash -LiteralPath "$root/$($entry.FullName)").Hash) {
                    throw "Payload mismatch $($entry.FullName)"
                }
            } finally { $stream.Dispose() }
        }
    } finally { $zip.Dispose() }
    Invoke-Payload "$root/Uninstall-Qgenie.exe"
    if ((Test-Path $link) -or (Test-Path "HKCU:\$key") -or (Test-Path "$root/Qgenie.exe")) { throw 'Incomplete uninstall' }
    foreach ($dir in $data) {
        if ([IO.File]::ReadAllText("$root/$dir/keep") -ne $token) { throw "Lost $dir" }
    }
    Invoke-Payload $setup
    Invoke-Payload "$root/Uninstall-Qgenie.exe"
    if ([IO.File]::ReadAllText("$root/data/config/keep") -ne $token) { throw 'Reinstall lost data' }
    Write-Output 'Installer, locked-file rollback, upgrade, ZIP parity and uninstall retention OK'
} finally {
    [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKey($key,$false)
    Remove-Item -LiteralPath $work.FullName -Recurse -Force
}
