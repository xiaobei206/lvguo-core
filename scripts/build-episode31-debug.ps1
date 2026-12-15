$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $RepoRoot

$Target = "x86_64-pc-windows-msvc"
$BuildDir = Join-Path $RepoRoot "target\$Target\release"
$OutputDir = Join-Path $RepoRoot "out\episode31-debug"
$AppDir = Join-Path $OutputDir "LvguoPC"

if (-not (Get-Command rustup -ErrorAction SilentlyContinue)) {
    throw "未找到 rustup。请先安装 Rust stable 工具链，并确保 rustup/cargo 在 PATH 中。"
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "未找到 cargo。请安装 Rust stable 工具链。"
}

Write-Host "==> 安装 Windows x64 MSVC target"
& rustup target add $Target
if ($LASTEXITCODE -ne 0) { throw "rustup target add 失败，退出码 $LASTEXITCODE" }

Write-Host "==> 构建绿果 Core + PC 桌面宿主（Release）"
Write-Host "    这会把 web-ui 静态文件嵌入宿主/Core 产物；首次构建需要联网下载 Cargo 依赖。"
& cargo build --workspace --release --target $Target
if ($LASTEXITCODE -ne 0) { throw "cargo build 失败，退出码 $LASTEXITCODE" }

$Exe = Join-Path $BuildDir "lvguo-pc.exe"
$Dll = Join-Path $BuildDir "lvguo_core.dll"
if (-not (Test-Path $Exe)) { throw "构建结束但没有找到 $Exe" }
if (-not (Test-Path $Dll)) { throw "构建结束但没有找到 $Dll" }

New-Item -ItemType Directory -Force -Path $AppDir | Out-Null
Copy-Item -Force $Exe (Join-Path $AppDir "lvguo-pc.exe")
Copy-Item -Force $Dll (Join-Path $AppDir "lvguo_core.dll")

@"
绿果 Episode 31 深度诊断构建
============================

1. 双击 lvguo-pc.exe 启动。
2. 在主界面点击“深度诊断”，或在同一地址打开 /pc/diagnostics.html。
3. 保持诊断页开启，回到主界面播放确认可正常播放的第 31 集。
4. 诊断页可按分类开关，按阶段/错误搜索，并复制当前分类、单条事件或所有错误。
5. 完成后导出完整 JSON（建议）以及 Markdown/TXT；将 JSON 提供给后续对照审计。

本目录包含配套核心 DLL；请勿只复制 EXE。
"@ | Set-Content -Encoding UTF8 -Path (Join-Path $AppDir "使用说明.txt")

Write-Host ""
Write-Host "构建完成：" -ForegroundColor Green
Write-Host "  EXE : $(Join-Path $AppDir 'lvguo-pc.exe')"
Write-Host "  DLL : $(Join-Path $AppDir 'lvguo_core.dll')"
Write-Host "  页面: 启动后点“深度诊断”或打开 /pc/diagnostics.html"
Write-Host ""
Write-Host "注意：此脚本仅构建本地诊断版，不安装、不改写正式版，也不会发布 Release。"
