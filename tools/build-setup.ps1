# Run after check-archives.py. Use Windows PowerShell or pwsh on Windows x64.
param([string]$Dist = 'dist')
$ErrorActionPreference = 'Stop'
$Dist = (Resolve-Path -LiteralPath $Dist).Path
$compiler = "$env:WINDIR\Microsoft.NET\Framework64\v4.0.30319\csc.exe"
$version = (Select-String -Path src-tauri/Cargo.toml -Pattern '^version\s*=\s*"([\d.]+(?:-[\w.-]+)?)"' | Select-Object -First 1).Matches[0].Groups[1].Value
if ($version -notmatch '^\d+\.\d+\.\d+(-[\w.-]+)?$') { throw 'Invalid version' }
$stage = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid()))
try {
    $zip = Join-Path $Dist 'Qgenie-windows-x64.zip'
    $out = Join-Path $Dist 'Qgenie-setup-x64.exe'
    $files = python -B -c "import runpy,json; print(json.dumps(sorted(runpy.run_path('tools/check-archives.py')['WIN_FILES'])))"
    if ($LASTEXITCODE) { throw 'Cannot load release file list' }
    $array = $files.Trim('[',']')
    "static class Payload { public const string Version = ""$version""; public static readonly string[] Files = { $array }; }" |
        Set-Content "$stage\Payload.cs" -Encoding UTF8
    $flags = @('/nologo','/optimize+','/target:winexe','/platform:x64','/codepage:65001','/win32icon:src-tauri\icons\icon.ico','/r:System.IO.Compression.dll')
    & $compiler @flags /define:REMOVE "/out:$stage\remove.exe" tools\setup.cs "$stage\Payload.cs"
    if ($LASTEXITCODE) { throw 'Uninstaller compilation failed' }
    & $compiler @flags "/resource:$zip,portable" "/resource:$stage\remove.exe,remove" "/out:$out" tools\setup.cs "$stage\Payload.cs"
    if ($LASTEXITCODE) { throw 'Installer compilation failed' }
    $payload = [Reflection.Assembly]::Load([IO.File]::ReadAllBytes($out)).GetManifestResourceStream('portable')
    try {
        if ((Get-FileHash $zip).Hash -ne (Get-FileHash -InputStream $payload).Hash) { throw 'Installer ZIP mismatch' }
    } finally { $payload.Dispose() }
} finally {
    Remove-Item -LiteralPath $stage.FullName -Recurse -Force
}
