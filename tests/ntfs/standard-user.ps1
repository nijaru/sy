# Run the compiled integration harness without an administrator group token.
# runas launches asynchronously; the child reports completion only after exit.
param([switch]$Child)
$ErrorActionPreference = 'Stop'
$work = Join-Path $PSScriptRoot 'target\standard-user'
$done = Join-Path $work 'exit-code'
$log = Join-Path $work 'test.log'
if ($Child) {
    $code = 1
    try {
        $principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
        if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
            throw 'Windows tests still have an administrator token'
        }
        'Windows administrator role: false' | Set-Content $log
        $exe = Get-Content (Join-Path $work 'test-exe')
        & $exe --nocapture *>> $log
        $code = $LASTEXITCODE
    } catch {
        "$_" | Add-Content $log
    } finally {
        Set-Content "$done.tmp" $code
        Move-Item "$done.tmp" $done
    }
    exit $code
}
New-Item -ItemType Directory -Force $work | Out-Null
Remove-Item -ErrorAction SilentlyContinue $done, $log
$exe = cargo test --locked --release --test windows --no-run --message-format=json |
    ForEach-Object { ConvertFrom-Json $_ } |
    Where-Object { $_.target.name -eq 'windows' -and $_.executable } |
    ForEach-Object { $_.executable }
if ($LASTEXITCODE -ne 0 -or !$exe) { throw 'Failed to build Windows test harness' }
Set-Content (Join-Path $work 'test-exe') $exe
& runas.exe /trustlevel:0x20000 "powershell.exe -NoProfile -NonInteractive -File `"$PSCommandPath`" -Child"
if ($LASTEXITCODE -ne 0) { throw 'Could not start normal-user test process' }
$deadline = [DateTime]::UtcNow.AddSeconds(90)
while (!(Test-Path $done)) {
    if ([DateTime]::UtcNow -gt $deadline) { throw 'Normal-user test harness did not finish' }
    Start-Sleep -Milliseconds 250
}
Get-Content $log
exit [int](Get-Content $done)
