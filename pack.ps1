# 编译发行版，摆成能直接运行的样子，放进 dist。
#
#   dist\mini-dock.exe
#   dist\mini-dock-settings.exe
#   dist\plugins\<标识>\{plugin.json, 程序}

$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

cargo build --release --workspace
if ($LASTEXITCODE) { exit $LASTEXITCODE }

$built = 'target\release'
# 正在运行的程序覆盖不了，先让它退出，任务栏会恢复原样
if (Test-Path dist\mini-dock.exe) {
    & dist\mini-dock.exe --quit | Out-Null
    # 窗口没了之后，守护进程和插件还要一小会儿才结束，那之前文件都占着
    $names = 'mini-dock', 'mini-dock-cpu', 'mini-dock-gpu', 'mini-dock-memory', 'mini-dock-network'
    Get-Process $names -ErrorAction SilentlyContinue |
        Where-Object Path -Like "$PSScriptRoot\dist\*" |
        Wait-Process -Timeout 5
}

New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item "$built\mini-dock.exe", "$built\mini-dock-settings.exe" dist
foreach ($manifest in Get-Item plugins\*\plugin.json) {
    $plugin = Get-Content -Raw -Encoding utf8 $manifest | ConvertFrom-Json
    $to = "dist\plugins\$($plugin.id)"
    New-Item -ItemType Directory -Force $to | Out-Null
    Copy-Item $manifest, "$built\$($plugin.command)" $to
}
Get-ChildItem -Recurse -File dist | ForEach-Object {
    '{0,8:n0} KB  {1}' -f ($_.Length / 1KB), (Resolve-Path -Relative $_.FullName)
}
