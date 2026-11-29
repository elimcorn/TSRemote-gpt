# Use $args instead of advanced parameter binding so Claude's flags are forwarded.
$ClaudeArgs = @($args)
$ErrorActionPreference = 'Stop'

$claude = Get-Command -Name 'claude' -CommandType Application -ErrorAction SilentlyContinue |
    Select-Object -First 1
if (-not $claude) {
    Write-Error 'Claude Code CLI was not found on PATH. Install Claude Code and reopen your terminal.' -ErrorAction Continue
    exit 127
}

Write-Warning 'This starts Claude Code with all permission prompts bypassed. It may run commands and modify or delete files.'
$confirmation = Read-Host 'Type YES to continue'
if ($confirmation -cne 'YES') {
    Write-Host 'Cancelled.'
    exit 1
}

& $claude.Source --dangerously-skip-permissions @ClaudeArgs
exit $LASTEXITCODE
