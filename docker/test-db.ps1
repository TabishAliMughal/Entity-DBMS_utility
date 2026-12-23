# Usage: docker/test-db.ps1 up|down [service ...]
# `up` waits until the servers are healthy. `down` removes the containers and their data.
param(
    [Parameter(Mandatory)][ValidateSet('up', 'down')][string]$Action,
    [Parameter(ValueFromRemainingArguments)][string[]]$Services
)
$ErrorActionPreference = 'Stop'
$envFile = Join-Path $PSScriptRoot '.env'
if (-not (Test-Path $envFile)) {
    # Random test password, never committed (.env is ignored). The suffix satisfies SQL Server's rules.
    Set-Content $envFile "SQV_DB_PASSWORD=$([guid]::NewGuid().ToString('N').Substring(0, 20))aA1" -Encoding ascii
}
$compose = @('compose', '--env-file', $envFile, '-f', (Join-Path $PSScriptRoot 'compose.yml'))
if ($Action -eq 'up') {
    docker @compose up -d --wait @Services
} elseif ($Services) {
    docker @compose rm -s -f -v @Services
} else {
    docker @compose down -v
}
exit $LASTEXITCODE
