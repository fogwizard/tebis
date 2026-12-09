# Cursor Agent (`agent` / `cursor-agent`) hook for tebis, Windows edition.
#
# PowerShell sibling of contrib/agent/agent-hook.sh. `stop` has no assistant
# text, so `afterAgentResponse` caches the reply and `stop` forwards it.
#
# Always exits 0. Never prints the reply.

$ErrorActionPreference = 'Continue'

# Fits one DingTalk/Telegram reply after HTML wrap (~4000).
$MaxChars = 3500

function Resolve-PipeName {
    $override = $env:NOTIFY_SOCKET_PATH
    if ($override) {
        if ($override -match '^\\\\\.\\pipe\\(.+)$') {
            return $Matches[1]
        }
        return $override
    }
    $user = if ($env:USERNAME) { $env:USERNAME } else { 'user' }
    return "tebis-$user-notify"
}

$PipeName = Resolve-PipeName

function Get-TextDir {
    if ($env:TEBIS_AGENT_TEXT_DIR) { return $env:TEBIS_AGENT_TEXT_DIR }
    $user = if ($env:USERNAME) { $env:USERNAME } else { 'user' }
    $root = if ($env:TEMP) { $env:TEMP } else { $env:TMP }
    if (-not $root) { $root = 'C:\Windows\Temp' }
    return (Join-Path $root "tebis-$user-agent-text")
}

function ConvertTo-SafeComponent {
    param([string]$Value)
    if (-not $Value) { return 'unknown' }
    return ($Value -replace '[^A-Za-z0-9._-]', '_')
}

function Get-CachePath {
    param([string]$Conversation, [string]$Generation)
    $conv = ConvertTo-SafeComponent $Conversation
    $gen = ConvertTo-SafeComponent $Generation
    return (Join-Path (Get-TextDir) "$conv--$gen")
}

function Save-ReplyText {
    param([string]$Path, [string]$Text)
    if (-not $Text) { return }
    $dir = Split-Path -Parent $Path
    try {
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $tmp = "$Path.write.$PID"
        [System.IO.File]::WriteAllText($tmp, $Text)
        Move-Item -LiteralPath $tmp -Destination $Path -Force
    } catch {
        return
    }
}

function Read-ReplyText {
    param([string]$Path)
    for ($i = 0; $i -lt 10; $i++) {
        if (Test-Path -LiteralPath $Path) {
            try {
                return [System.IO.File]::ReadAllText($Path)
            } catch {
                return $null
            }
        }
        Start-Sleep -Milliseconds 50
    }
    return $null
}

function Tail-Trim {
    param([string]$Text)
    if (-not $Text) { return $null }
    if ($Text.Length -le $MaxChars) { return $Text }
    return '…' + $Text.Substring($Text.Length - $MaxChars)
}

function Forward {
    param(
        [string]$Text,
        [string]$Kind,
        [string]$Cwd,
        [string]$Session
    )
    if (-not $Text) { return }

    $payload = [pscustomobject]@{
        text    = $Text
        kind    = $Kind
        cwd     = $Cwd
        session = $Session
    } | ConvertTo-Json -Compress -Depth 4

    try {
        $pipe = New-Object System.IO.Pipes.NamedPipeClientStream(
            '.',
            $PipeName,
            [System.IO.Pipes.PipeDirection]::InOut,
            [System.IO.Pipes.PipeOptions]::None,
            [System.Security.Principal.TokenImpersonationLevel]::Identification
        )
        try {
            $pipe.Connect(2000)
        } catch {
            return
        }
        $writer = New-Object System.IO.StreamWriter($pipe)
        $writer.NewLine = "`n"
        $writer.WriteLine($payload)
        $writer.Flush()
        $writer.Dispose()
        $pipe.Dispose()
    } catch {
        return
    }
}

$rawInput = [Console]::In.ReadToEnd()
if (-not $rawInput) { exit 0 }

try {
    $in = $rawInput | ConvertFrom-Json -ErrorAction Stop
} catch {
    exit 0
}

$event = $in.hook_event_name
if (-not $event) { exit 0 }

$conv = if ($in.conversation_id) { $in.conversation_id } elseif ($in.session_id) { $in.session_id } else { '' }
$gen = if ($in.generation_id) { $in.generation_id } else { '' }
$session = if ($in.session_id) { $in.session_id } elseif ($in.conversation_id) { $in.conversation_id } else { '' }
$cwd = ''
if ($in.workspace_roots -and $in.workspace_roots.Count -gt 0) {
    $cwd = [string]$in.workspace_roots[0]
} elseif ($in.cwd) {
    $cwd = [string]$in.cwd
}
$file = Get-CachePath -Conversation $conv -Generation $gen

switch ($event) {
    'beforeSubmitPrompt' {
        Forward -Text '模型正在思考中' -Kind 'start' -Cwd $cwd -Session $session
    }
    'beforeShellExecution' {
        $cmd = if ($in.command) { [string]$in.command } else { '' }
        if ($cmd) {
            $notice = "Run this command?`n`n$cmd`n`n回复 y 执行一次，n 跳过。"
            $trimmed = Tail-Trim $notice
            if ($trimmed) {
                Forward -Text $trimmed -Kind 'permission_prompt' -Cwd $cwd -Session $session
            }
        }
    }
    'afterAgentResponse' {
        $text = if ($in.text) { [string]$in.text } else { '' }
        if ($text) { Save-ReplyText -Path $file -Text $text }
    }
    'stop' {
        $raw = Read-ReplyText -Path $file
        if (-not $raw) { exit 0 }
        Remove-Item -LiteralPath $file -Force -ErrorAction SilentlyContinue
        $summary = Tail-Trim $raw
        if ($summary) {
            Forward -Text $summary -Kind 'stop' -Cwd $cwd -Session $session
        }
    }
    default { exit 0 }
}

exit 0
