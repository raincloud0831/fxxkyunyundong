param(
    [switch]$BackendOnly,
    [switch]$GuiOnly
)

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$release = Join-Path $root "release"
$build = Join-Path $root "build\rust"
$embeddedDir = Join-Path $root "gui\embedded"
New-Item -ItemType Directory -Force -Path $release, $build, $embeddedDir | Out-Null
$python = (Get-Command python -ErrorAction Stop).Source
$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
if ($cargoCmd) {
    $cargo = $cargoCmd.Source
} else {
    $cargo = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
}
if (-not (Test-Path -LiteralPath $cargo)) { throw "未找到 cargo，请安装 Rust stable 工具链" }
$env:Path = (Split-Path $cargo) + ";" + $env:Path
Push-Location $root
try {
    if (-not $GuiOnly) {
        Write-Host "[1/2] 构建 Python 业务后端（不含 PyQt6）并准备内嵌..."
        $log = Join-Path $build "backend_build.log"
        $sidecarDir = Join-Path $build "sidecar"
        $oldNativePref = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        & $python -m PyInstaller --noconfirm --clean --onefile --windowed `
            --name "fxxkyunyundong-backend" `
            --exclude-module PyQt6 --exclude-module PyQt5 --exclude-module PySide6 `
            --exclude-module tkinter --exclude-module numpy --exclude-module pandas `
            --exclude-module matplotlib --exclude-module PIL --exclude-module unittest `
            --distpath "$sidecarDir" --workpath "$build\backend" --specpath "$build\backend" `
            "$root\backend_server.py" *> $log
        $nativeCode = $LASTEXITCODE
        $ErrorActionPreference = $oldNativePref
        if ($nativeCode -ne 0) {
            Get-Content -LiteralPath $log -Tail 40
            throw "sidecar 构建失败（退出码 $nativeCode）"
        }
        Copy-Item (Join-Path $sidecarDir "fxxkyunyundong-backend.exe") `
            (Join-Path $embeddedDir "fxxkyunyundong-backend.exe") -Force
        Write-Host "      完成：已准备内嵌业务后端"
    }
    if (-not $BackendOnly) {
        Write-Host "[2/2] 构建 Rust GUI（tao + wry / WebView2）..."
        Push-Location (Join-Path $root "gui")
        try {
            $oldNativePref = $ErrorActionPreference
            $ErrorActionPreference = "Continue"
            & $cargo build --release 2>&1 | Tee-Object -FilePath (Join-Path $build "cargo_build.log") | Select-Object -Last 8
            $nativeCode = $LASTEXITCODE
            $ErrorActionPreference = $oldNativePref
            if ($nativeCode -ne 0) { throw "cargo build 失败（退出码 $nativeCode）" }
        }
        finally {
            Pop-Location
        }
        Copy-Item (Join-Path $root "gui\target\release\fxxkyunyundong-gui.exe") `
            (Join-Path $release "fxxkyunyundong.exe") -Force
        $oldSidecar = Join-Path $release "fxxkyunyundong-backend.exe"
        if (Test-Path -LiteralPath $oldSidecar) { Remove-Item -LiteralPath $oldSidecar -Force }
        Write-Host "      完成：release\fxxkyunyundong.exe"
    }
    Get-ChildItem -LiteralPath $release -File |
        Where-Object { $_.Name -eq "fxxkyunyundong.exe" } |
        ForEach-Object { "{0}  {1:N2} MB" -f $_.Name, ($_.Length / 1MB) }
}
finally {
    Pop-Location
}
