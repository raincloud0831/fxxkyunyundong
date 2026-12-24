param(
    [switch]$DebugBuild
)

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$release = Join-Path $root "release"
$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
if ($cargoCmd) {
    $cargo = $cargoCmd.Source
} else {
    $cargo = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
}
if (-not (Test-Path -LiteralPath $cargo)) { throw "未找到 cargo，请安装 Rust stable 工具链" }
$env:Path = (Split-Path $cargo) + ";" + $env:Path
New-Item -ItemType Directory -Force -Path $release | Out-Null

Push-Location $root
try {
    $profile = if ($DebugBuild) { "debug" } else { "release" }
    $hasIssuer = Test-Path -LiteralPath (Join-Path $root "src\bin\issuer.rs")
    $buildArgs = @("build")
    if (-not $DebugBuild) { $buildArgs += "--release" }
    if ($hasIssuer) { $buildArgs += @("--features", "admin-issuer") }
    Write-Host "[build] cargo $($buildArgs -join ' ')"
    & $cargo @buildArgs
    if ($LASTEXITCODE -ne 0) { throw "cargo build 失败（退出码 $LASTEXITCODE）" }

    $outDir = Join-Path $root "target\$profile"
    # 旧版的命令行与旧命名的签发器不再产出，顺手清掉 release 里的历史残留
    foreach ($legacy in @("fxxkyunyundong-cli.exe", "fxxkyunyundong-issuer.exe")) {
        $legacyPath = Join-Path $release $legacy
        if (Test-Path -LiteralPath $legacyPath) { Remove-Item -LiteralPath $legacyPath -Force }
    }
    $targets = @(
        @{ Src = "fxxkyunyundong.exe"; Dst = "fxxkyunyundong.exe" }
    )
    if ($hasIssuer) {
        $targets += @{ Src = "fxxkyunyundong-issuer.exe"; Dst = "激活码签发工具.exe" }
    }
    foreach ($t in $targets) {
        $src = Join-Path $outDir $t.Src
        if (-not (Test-Path -LiteralPath $src)) { throw "构建产物缺失：$src" }
        Copy-Item -LiteralPath $src -Destination (Join-Path $release $t.Dst) -Force
    }
    Get-ChildItem -LiteralPath $release -File |
        Where-Object { $_.Extension -eq ".exe" } |
        ForEach-Object { "{0}  {1:N2} MB" -f $_.Name, ($_.Length / 1MB) }
}
finally {
    Pop-Location
}
