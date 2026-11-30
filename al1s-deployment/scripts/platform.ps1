param(
    [ValidateSet("start", "start-tls", "stop", "stop-tls", "restart", "restart-tls", "status", "logs", "config", "config-tls", "migrate", "test", "kernel-test", "execution-test", "import-scripts")]
    [string]$Command = "start"
)

$ErrorActionPreference = "Stop"
$WorkspaceRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$Launcher = Join-Path $PSScriptRoot 'Manage-Platform.ps1'
$Actions = @{
    'start' = 'Start'
    'start-tls' = 'Start'
    'stop' = 'Stop'
    'stop-tls' = 'Stop'
    'status' = 'Status'
    'logs' = 'Logs'
    'config' = 'Validate'
    'config-tls' = 'Validate'
    'migrate' = 'Migrate'
}
if ($Actions.ContainsKey($Command)) {
    & $Launcher -Action $Actions[$Command]
    return
}
switch -Regex ($Command) {
    '^restart(-tls)?$' {
        & $Launcher -Action Stop
        & $Launcher -Action Start
    }
    '^test$' {
        foreach ($Target in @(
            @{ Tag = 'al1s-next-backend-test'; Path = 'backend/al1s-backend' },
            @{ Tag = 'al1s-next-frontend-test'; Path = 'al1s-frontend' }
        )) {
            & docker build --target test -t $Target.Tag (Join-Path $WorkspaceRoot $Target.Path)
            if ($LASTEXITCODE -ne 0) { throw "Test image build failed: $($Target.Tag)" }
            & docker run --rm $Target.Tag
            if ($LASTEXITCODE -ne 0) { throw "Test image failed: $($Target.Tag)" }
        }
    }
    '^(kernel-test|execution-test)$' {
        & (Join-Path $PSScriptRoot 'Test-ExecutionKernel.ps1')
        if ($LASTEXITCODE -ne 0) { throw "Execution kernel tests failed with exit code $LASTEXITCODE" }
    }
    '^import-scripts$' {
        & (Join-Path $PSScriptRoot 'Import-MaaArchive.ps1')
        if ($LASTEXITCODE -ne 0) { throw "Maa script import failed with exit code $LASTEXITCODE" }
    }
}
