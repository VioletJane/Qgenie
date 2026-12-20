# 准备内置 Node（Windows）
#
# Qgenie 的插件运行时需要 node.exe。发行版把它放在 `<程序目录>\runtime\node\node.exe`，
# 运行时优先探测这个位置（见 runtime::node_candidates）。
#
# 这个脚本做两件事，按顺序尝试：
#   1. 从本机已有的 Node 复制一份（最快，离线可用）
#   2. 本机没有就下载官方 LTS 压缩包并解出 node.exe
#
# 用法（在仓库根目录）：
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools/prepare-node.ps1
#   powershell ... -File tools/prepare-node.ps1 -Dest runtime/node
#   powershell ... -File tools/prepare-node.ps1 -From "D:\other\node.exe"
#
# 为什么不用 "精简版"：Node 官方不提供可裁剪构建，几个开关（--without-npm 等）
# 最多省 10–15%，还要自己编译和维护多平台产物。实测 node.exe 89MB、zip 后 33MB，
# 直接内置完整二进制是最省事且行为可预测的选择。
param(
  [string]$Dest = "runtime/node",
  [string]$From = "",
  [string]$Version = "v22.14.0"
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$destDir = if ([System.IO.Path]::IsPathRooted($Dest)) { $Dest } else { Join-Path $root $Dest }
$destExe = Join-Path $destDir "node.exe"

function Report($msg) { Write-Host $msg }

if (Test-Path $destExe) {
  $v = & $destExe --version 2>$null
  Report "已存在：$destExe ($v)。要覆盖就先删掉它。"
  exit 0
}

New-Item -ItemType Directory -Force -Path $destDir | Out-Null

# 1) 显式指定
if ($From) {
  if (-not (Test-Path $From)) { throw "指定的 node 不存在：$From" }
  Copy-Item $From $destExe -Force
  Report "已从 $From 复制到 $destExe"
  exit 0
}

# 2) 本机已有的 Node（PATH / 常见安装位置）
$candidates = @()
$cmd = Get-Command node -ErrorAction SilentlyContinue
if ($cmd) { $candidates += $cmd.Source }
foreach ($envName in @("ProgramFiles", "ProgramFiles(x86)", "LOCALQGENIE_HOME")) {
  $base = [Environment]::GetEnvironmentVariable($envName)
  if ($base) { $candidates += (Join-Path $base "nodejs\node.exe") }
}
$hit = $candidates | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
if ($hit) {
  Copy-Item $hit $destExe -Force
  $v = & $destExe --version
  Report "已从本机复制：$hit ($v) -> $destExe"
  exit 0
}

# 3) 下载官方 LTS
$url = "https://nodejs.org/dist/$Version/win-x64/node.exe"
Report "本机没有 Node，尝试下载：$url"
$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("node-" + [guid]::NewGuid().ToString("N") + ".exe")
try {
  Invoke-WebRequest -Uri $url -OutFile $tmp -UseBasicParsing
  Copy-Item $tmp $destExe -Force
  $v = & $destExe --version
  Report "已下载 $Version ($v) -> $destExe"
} catch {
  throw "下载失败：$($_.Exception.Message)。可以手动从 nodejs.org 下载 node.exe 放到 $destExe，或用 -From 指定已有文件。"
} finally {
  if (Test-Path $tmp) { Remove-Item $tmp -Force -ErrorAction SilentlyContinue }
}
