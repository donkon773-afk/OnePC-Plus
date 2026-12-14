<#
OnePC Plus — режим единого компьютера через встроенный OpenSSH Server Windows.

Запуск от администратора на каждой машине:
  .\unified-ssh.ps1 -Install                 # поставить и закрыть sshd: только ключи, только локальная подсеть
  .\unified-ssh.ps1 -Authorize <файл.pub>    # доверить ключ другой машины (полный доступ администратора)
  .\unified-ssh.ps1 -Status                  # что настроено, ключ этой машины для другой
  .\unified-ssh.ps1 -Uninstall               # убрать sshd, правило брандмауэра и доверенные ключи OnePC

Ключ клиента OnePC: %USERPROFILE%\.ssh\onepc_ed25519 (создаётся при -Install).
Доверенные ключи администраторов: %ProgramData%\ssh\administrators_authorized_keys (метка onepc-*).
#>
[CmdletBinding()]
param(
    [switch]$Install,
    [string]$Authorize,
    [switch]$Status,
    [switch]$Uninstall
)
$ErrorActionPreference = 'Stop'

function Assert-Admin {
    $p = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
    if (-not $p.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Запустите PowerShell от имени администратора.'
    }
}

$SshDir   = Join-Path $env:ProgramData 'ssh'
$Config   = Join-Path $SshDir 'sshd_config'
$AdminKeys = Join-Path $SshDir 'administrators_authorized_keys'
$ClientKey = Join-Path $env:USERPROFILE '.ssh\onepc_ed25519'
$RuleName = 'OnePC-OpenSSH-LAN'
$Marker   = '# OnePC unified mode'

function Set-AdminKeysAcl {
    # sshd принимает этот файл только если доступ есть лишь у Administrators и SYSTEM.
    icacls $AdminKeys /inheritance:r /grant '*S-1-5-32-544:F' /grant '*S-1-5-18:F' | Out-Null
}

function Set-SshdOption([string]$Name, [string]$Value) {
    $lines = Get-Content -LiteralPath $Config
    $re = "^\s*#?\s*$Name\s"
    $hit = $false
    $lines = foreach ($l in $lines) {
        if (-not $hit -and $l -match $re -and $l -notmatch '^\s*Match\s') { $hit = $true; "$Name $Value" } else { $l }
    }
    if (-not $hit) {
        # Параметры должны стоять до первого блока Match.
        $i = [Array]::FindIndex([string[]]$lines, [Predicate[string]]{ param($x) $x -match '^\s*Match\s' })
        if ($i -lt 0) { $lines += "$Name $Value" } else { $lines = $lines[0..($i-1)] + "$Name $Value" + $lines[$i..($lines.Count-1)] }
    }
    Set-Content -LiteralPath $Config -Value $lines -Encoding ascii
}

if ($Install) {
    Assert-Admin
    if (-not (Get-Service sshd -ErrorAction SilentlyContinue)) {
        $cap = Get-WindowsCapability -Online -Name 'OpenSSH.Server*' -ErrorAction SilentlyContinue | Select-Object -First 1
        $ok = $false
        if ($cap) {
            try { Write-Host "Устанавливаю $($cap.Name)…"; Add-WindowsCapability -Online -Name $cap.Name | Out-Null; $ok = $true }
            catch { Write-Host "Компонент Windows недоступен ($($_.Exception.Message)). Ставлю официальную сборку Microsoft через winget." }
        }
        if (-not $ok) {
            # Облегчённые сборки Windows без «компонентов по запросу»: Win32-OpenSSH от Microsoft (MSI).
            winget install --id Microsoft.OpenSSH.Preview --exact --silent --accept-package-agreements --accept-source-agreements
            if (-not (Get-Service sshd -ErrorAction SilentlyContinue)) { throw 'Служба sshd так и не появилась.' }
        }
    }
    # Первый запуск создаёт ключи хоста и sshd_config.
    Set-Service sshd -StartupType Automatic
    Start-Service sshd
    Start-Sleep -Seconds 2
    Stop-Service sshd

    Copy-Item -LiteralPath $Config -Destination "$Config.onepc-backup" -Force -ErrorAction SilentlyContinue
    Set-SshdOption 'PubkeyAuthentication' 'yes'
    Set-SshdOption 'PasswordAuthentication' 'no'
    Set-SshdOption 'PermitEmptyPasswords' 'no'
    Set-SshdOption 'KbdInteractiveAuthentication' 'no'
    Set-SshdOption 'MaxAuthTries' '3'
    Set-SshdOption 'LoginGraceTime' '30'
    Set-SshdOption 'AllowGroups' 'administrators'
    Set-SshdOption 'LogLevel' 'VERBOSE'

    if (-not (Test-Path -LiteralPath $AdminKeys)) { New-Item -ItemType File -Path $AdminKeys | Out-Null }
    Set-AdminKeysAcl

    # Оболочка по умолчанию — PowerShell.
    New-ItemProperty -Path 'HKLM:\SOFTWARE\OpenSSH' -Name DefaultShell -Force `
        -Value "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -PropertyType String | Out-Null

    # Брандмауэр: штатное правило выключаем, своё — только частная сеть и только локальная подсеть.
    Get-NetFirewallRule -Name 'OpenSSH-Server-In-TCP' -ErrorAction SilentlyContinue | Disable-NetFirewallRule
    Get-NetFirewallRule -DisplayName $RuleName -ErrorAction SilentlyContinue | Remove-NetFirewallRule
    New-NetFirewallRule -DisplayName $RuleName -Direction Inbound -Protocol TCP -LocalPort 22 `
        -Profile Private -RemoteAddress LocalSubnet -Action Allow | Out-Null

    Start-Service sshd

    # Ключ клиента OnePC для входа на другие машины.
    if (-not (Test-Path -LiteralPath $ClientKey)) {
        New-Item -ItemType Directory -Force -Path (Split-Path $ClientKey) | Out-Null
        & ssh-keygen.exe -q -t ed25519 -N '""' -C "onepc-$env:COMPUTERNAME" -f $ClientKey
        if ($LASTEXITCODE -ne 0) { throw 'ssh-keygen не создал ключ' }
    }
    Write-Host "Готово. sshd слушает порт 22 только для локальной подсети, вход только по ключу."
    Write-Host "Ключ этой машины для другой: $ClientKey.pub"
}

if ($Authorize) {
    Assert-Admin
    $line = (Get-Content -LiteralPath $Authorize -Raw).Trim()
    if ($line -notmatch '^ssh-ed25519 [A-Za-z0-9+/=]+ onepc-[\w-]+$') {
        throw 'Ожидается один открытый ключ ssh-ed25519 с меткой onepc-<имя ПК>.'
    }
    $tag = $line.Split(' ')[2]
    $keep = @(Get-Content -LiteralPath $AdminKeys -ErrorAction SilentlyContinue | Where-Object { $_ -and $_ -notmatch " $tag$" })
    Set-Content -LiteralPath $AdminKeys -Value ($keep + $line) -Encoding ascii
    Set-AdminKeysAcl
    Write-Host "Доверен ключ $tag (полный доступ администратора по SSH)."
}

if ($Status) {
    $svc = Get-Service sshd -ErrorAction SilentlyContinue
    "sshd: " + ($(if ($svc) { "$($svc.Status), $($svc.StartType)" } else { 'не установлен' }))
    "правило брандмауэра: " + [bool](Get-NetFirewallRule -DisplayName $RuleName -ErrorAction SilentlyContinue)
    "доверенные ключи OnePC: " + ((Get-Content -LiteralPath $AdminKeys -ErrorAction SilentlyContinue | Where-Object { $_ -match ' onepc-' } | ForEach-Object { $_.Split(' ')[2] }) -join ', ')
    "пользователь для входа сюда: $env:USERNAME"
    if (Test-Path "$ClientKey.pub") { "ключ этой машины: " + (Get-Content "$ClientKey.pub") }
}

if ($Uninstall) {
    Assert-Admin
    Get-NetFirewallRule -DisplayName $RuleName -ErrorAction SilentlyContinue | Remove-NetFirewallRule
    if (Test-Path -LiteralPath $AdminKeys) {
        $keep = @(Get-Content -LiteralPath $AdminKeys | Where-Object { $_ -and $_ -notmatch ' onepc-' })
        Set-Content -LiteralPath $AdminKeys -Value $keep -Encoding ascii
    }
    Stop-Service sshd -ErrorAction SilentlyContinue
    Set-Service sshd -StartupType Disabled -ErrorAction SilentlyContinue
    if (Test-Path "$Config.onepc-backup") { Copy-Item "$Config.onepc-backup" $Config -Force }
    Write-Host 'sshd остановлен и отключён, ключи OnePC и правило брандмауэра удалены.'
}
