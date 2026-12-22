# LiveLoom Recorder Windows 一键构建脚本（原生无 WebView，输出便携 ZIP 与 Inno Setup 安装包）
# 用法：在仓库根目录执行 `powershell -ExecutionPolicy Bypass -File packaging\windows\build-windows.ps1`

param(
    [string]$Version = "",
    [switch]$SkipWeb
)

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..")

if ([string]::IsNullOrWhiteSpace($Version)) {
    $cargoToml = Get-Content (Join-Path $RepoRoot "Cargo.toml") -Raw
    if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') {
        $Version = $Matches[1]
    } else {
        $Version = "0.1.0"
    }
}

Write-Host "==> 构建 LiveLoom Recorder v$Version (Windows 原生无 WebView)" -ForegroundColor Cyan

if (-not $SkipWeb) {
    Push-Location (Join-Path $RepoRoot "web")
    try {
        if (Test-Path "package-lock.json") {
            npm ci
        } else {
            npm install
        }
        if ($LASTEXITCODE) { throw "npm install failed" }
        npm run build
        if ($LASTEXITCODE) { throw "Web build failed" }
    } finally {
        Pop-Location
    }
}

Push-Location $RepoRoot
try {
    cargo build --release --locked
    if ($LASTEXITCODE) { throw "Recorder build failed" }
    $assets = Join-Path $RepoRoot "target\bundled-audio"
    & (Join-Path $PSScriptRoot "audio-assets.ps1") -Destination $assets

    $exePath = Join-Path $RepoRoot "target\release\liveloom-recorder.exe"
    if (-not (Test-Path $exePath)) {
        throw "未找到编译产物：$exePath"
    }

    $outDir = Join-Path $RepoRoot "dist\windows"
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null

    # 1. 生成绿色便携压缩包
    $stageDir = Join-Path $env:TEMP ("liveloom-recorder-stage-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
    try {
        # Use the same audio-only layout as the installer, including on incremental builds.
        $models = New-Item -ItemType Directory -Path (Join-Path $stageDir "models")
        foreach ($key in @("zh", "ced", "zip")) {
            Copy-Item -LiteralPath (Join-Path $assets "models\$key") -Recurse -Destination $models.FullName
        }
        Copy-Item -LiteralPath (Join-Path $assets "ffmpeg") -Recurse -Destination $stageDir
        Copy-Item -LiteralPath (Join-Path $assets "Audio-Notice.txt"), (Join-Path $assets "Apache-2.0.txt") -Destination $stageDir
        Copy-Item $exePath (Join-Path $stageDir "liveloom-recorder.exe")
        Copy-Item (Join-Path $RepoRoot "README.md") (Join-Path $stageDir "README.md")
        Copy-Item (Join-Path $RepoRoot "LICENSE") (Join-Path $stageDir "LICENSE")
        $zipPath = Join-Path $outDir "LiveLoom-Recorder-$Version-windows-x64-portable.zip"
        if (Test-Path $zipPath) { Remove-Item $zipPath -Force }
        Compress-Archive -CompressionLevel Fastest -Path (Join-Path $stageDir "*") -DestinationPath $zipPath
        Write-Host "已生成便携包：$zipPath" -ForegroundColor Green
    } finally {
        Remove-Item $stageDir -Recurse -Force -ErrorAction SilentlyContinue
    }

    # 2. 如已安装 Inno Setup 6，则编译安装包
    $isccCandidates = @(
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "${env:ProgramFiles}\Inno Setup 6\ISCC.exe",
        "ISCC.exe"
    )
    $iscc = $isccCandidates | Where-Object {
        if ($_ -eq "ISCC.exe") { [bool](Get-Command ISCC.exe -ErrorAction SilentlyContinue) }
        else { Test-Path $_ }
    } | Select-Object -First 1

    if ($iscc) {
        $env:LIVELOOM_VERSION = $Version
        & $iscc (Join-Path $PSScriptRoot "liveloom-recorder.iss")
        if ($LASTEXITCODE -ne 0) {
            throw "Inno Setup 编译失败（ISCC 退出码 $LASTEXITCODE）"
        }
        $setupPath = Join-Path $outDir "LiveLoom-Recorder-$Version-windows-x64-setup.exe"
        if (-not (Test-Path -LiteralPath $setupPath)) {
            throw "未生成 Windows 安装包：$setupPath"
        }
        Write-Host "已生成 Windows 安装包：$setupPath" -ForegroundColor Green
    } else {
        Write-Warning "未检测到 Inno Setup 6 (ISCC.exe)，已跳过 Setup.exe 编译；便携 ZIP 已生成。"
    }
} finally {
    Pop-Location
}
