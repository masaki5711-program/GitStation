# GitStation CLI (gstn) installer for Windows (ADR-0042, runbook cli-distribution).
#
#   irm __GSTN_BASE_URL__/-/gstn/install.ps1 | iex
#
# Windows PowerShell 5.1 or later, no administrator rights. What it does:
#   1. asks for an access token (read_api) without echoing it; the token is
#      never written to disk and never passed as a command-line argument;
#   2. downloads gstn.exe with that token (no Mark-of-the-Web, so SmartScreen
#      does not block it) and checks its SHA-256 against the server's list and
#      the X-Checksum-Sha256 header; on a mismatch nothing is installed;
#   3. installs it to %LOCALAPPDATA%\Programs\gstn (re-running updates it) and
#      adds that folder to the user's PATH;
#   4. writes %APPDATA%\gstn\config.toml with this server's URL (an existing
#      file pointing elsewhere is kept as a backup);
#   5. signs in (the token goes to `gstn auth login --with-token` on stdin),
#      sets up git (`gstn auth git-credential --install`) and shows
#      `gstn auth status`;
#   6. connects this PC (`gstn setup`, plan 24: approve it in the browser;
#      the PC's own tokens then renew themselves). A failure here leaves gstn
#      installed and says to run `gstn setup` later.
# The server wrote its public base URL below; this file holds no secret.

& {
    Set-StrictMode -Version 2.0
    $ErrorActionPreference = 'Stop'
    # The progress bar makes Invoke-WebRequest on PowerShell 5.1 many times slower.
    $ProgressPreference = 'SilentlyContinue'

    $GstnBase = '__GSTN_BASE_URL__'
    $GstnTarget = 'windows-x86_64'
    # Held in this block only (never in the script or global scope: under `iex` the
    # script scope is the user's session).
    $state = @{ Token = $null }

    function Write-GstnStep([string]$Message) { Write-Host "==> $Message" -ForegroundColor Cyan }
    function Write-GstnWarn([string]$Message) { Write-Host "警告: $Message" -ForegroundColor Yellow }

    # A failure the user can act on: the message says why and what to do.
    function Stop-Gstn([string]$Message) { throw [System.InvalidOperationException]::new($Message) }

    function Test-GstnLoopback([System.Uri]$Uri) {
        $h = $Uri.Host.Trim('[', ']')
        if ($h -eq 'localhost') { return $true }
        $ip = $null
        if ([System.Net.IPAddress]::TryParse($h, [ref]$ip)) { return [System.Net.IPAddress]::IsLoopback($ip) }
        return $false
    }

    function Get-GstnHeader($Response, [string]$Name) {
        foreach ($k in @($Response.Headers.Keys)) {
            if ($k -eq $Name) { return [string]$Response.Headers[$k] }
        }
        return $null
    }

    # The reason of a failed web request, without the token or a response body.
    function Get-GstnWebReason($ErrorRecord) {
        $ex = $ErrorRecord.Exception
        $resp = $null
        if ($ex.PSObject.Properties['Response']) { $resp = $ex.Response }
        if ($null -ne $resp -and $resp.PSObject.Properties['StatusCode']) {
            $code = [int]$resp.StatusCode
            switch ($code) {
                401 { return "HTTP 401: トークンが正しくないか、期限が切れています。画面で新しいトークンを作ってください。" }
                403 { return "HTTP 403: トークンに read_api のスコープがありません。read_api を付けたトークンを作ってください。" }
                404 { return "HTTP 404: このサーバーは Windows 版の gstn を配布していません。管理者に連絡してください。" }
                default { return "HTTP ${code}: サーバーが要求を断りました。時間をおいて試すか、管理者に連絡してください。" }
            }
        }
        return "サーバーに接続できませんでした（$($ex.Message)）。ネットワークと URL $GstnBase を確かめてください。"
    }

    function Invoke-GstnWeb([string]$Path, [hashtable]$Extra) {
        $params = @{
            Uri                = "$GstnBase$Path"
            Headers            = @{ Authorization = "Bearer $($state.Token)" }
            UseBasicParsing    = $true
            MaximumRedirection = 0
            TimeoutSec         = 600
        }
        if ($null -ne $Extra) { foreach ($k in $Extra.Keys) { $params[$k] = $Extra[$k] } }
        try {
            $resp = Invoke-WebRequest @params
        } catch {
            Stop-Gstn (Get-GstnWebReason $_)
        }
        # A redirect is never followed (the token would go along).
        if ([int]$resp.StatusCode -ne 200) {
            Stop-Gstn "HTTP $([int]$resp.StatusCode): サーバーが想定と違う応答をしました（$Path）。管理者に連絡してください。"
        }
        return $resp
    }

    function Read-GstnToken {
        Write-Host ''
        Write-Host 'GitStation の画面（設定 → アクセストークン）で、read_api のスコープを付けたトークンを作ってください。'
        Write-Host '入力した文字は画面に出ません。トークンはファイルにも保存しません（OS の資格情報マネージャーに保存します）。'
        $secure = $null
        try {
            $secure = Read-Host -AsSecureString 'トークンを貼り付けて Enter'
        } catch {
            Stop-Gstn 'トークンを読み取れませんでした。対話のできる PowerShell の画面で実行してください。'
        }
        if ($null -eq $secure -or $secure.Length -eq 0) { Stop-Gstn 'トークンが入力されませんでした。' }
        $bstr = [System.Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure)
        try {
            $plain = [System.Runtime.InteropServices.Marshal]::PtrToStringBSTR($bstr)
        } finally {
            [System.Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr)
            $secure.Dispose()
        }
        $plain = $plain.Trim()
        if ($plain -cnotmatch '^fgp_[0-9a-f]{16}_[0-9a-f]{64}$') {
            Stop-Gstn 'トークンの形が違います（fgp_ で始まる文字列をそのまま貼り付けてください）。'
        }
        $state.Token = $plain
    }

    # The user's PATH from the registry, keeping %VARIABLES% unexpanded.
    function Add-GstnUserPath([string]$Dir) {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        if ($null -eq $key) { Stop-Gstn 'ユーザーの環境変数（HKCU\Environment）を開けませんでした。' }
        try {
            $raw = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $parts = @($raw -split ';' | Where-Object { $_ -ne '' })
            $present = $false
            foreach ($p in $parts) {
                $expanded = [System.Environment]::ExpandEnvironmentVariables($p).TrimEnd('\')
                if ($expanded -ieq $Dir.TrimEnd('\')) { $present = $true }
            }
            if (-not $present) {
                $new = (@($parts) + $Dir) -join ';'
                $key.SetValue('Path', $new, [Microsoft.Win32.RegistryValueKind]::ExpandString)
                # Tell Explorer the environment changed (new terminals see the PATH).
                [System.Environment]::SetEnvironmentVariable('GSTN_INSTALLER_NOTIFY', $null, 'User')
                Write-Host "PATH に $Dir を足しました（新しく開いたターミナルから有効です）。"
            }
        } finally {
            $key.Close()
        }
        if (-not (@($env:Path -split ';') | Where-Object { $_.TrimEnd('\') -ieq $Dir.TrimEnd('\') })) {
            $env:Path = "$env:Path;$Dir"
        }
    }

    function Write-GstnConfig([string]$Dir, [bool]$AllowHttp) {
        $file = Join-Path $Dir 'config.toml'
        $lines = @("host = `"$GstnBase`"")
        if ($AllowHttp) { $lines += 'allow_http = true' }
        $kept = @('# gstn の設定（GitStation のインストーラーが書きました）。')
        if (Test-Path -LiteralPath $file) {
            $old = [System.IO.File]::ReadAllText($file)
            $m = [regex]::Match($old, '(?m)^\s*host\s*=\s*"([^"]*)"')
            $oldHost = $null
            if ($m.Success) { $oldHost = $m.Groups[1].Value.TrimEnd('/') }
            $hasAllow = [regex]::IsMatch($old, '(?m)^\s*allow_http\s*=\s*true\s*$')
            if ($oldHost -eq $GstnBase -and ($hasAllow -or -not $AllowHttp)) {
                Write-Host "設定 $file はこのサーバーを指しています。そのまま使います。"
                return
            }
            $backup = "$file.bak-" + (Get-Date -Format 'yyyyMMddHHmmss')
            Copy-Item -LiteralPath $file -Destination $backup
            if ($null -ne $oldHost -and $oldHost -ne $GstnBase) {
                Write-GstnWarn "設定 $file は別のサーバー（$oldHost）を指していました。このサーバー（$GstnBase）に書き換えます。元の設定は $backup に残しました。"
            } else {
                Write-Host "設定 $file を書き直します。元の設定は $backup に残しました。"
            }
            # Keep every other setting (ca_file, timeouts, [update]); host and
            # allow_http go first, before any table.
            $kept = @($old -split "`r?`n" | Where-Object { $_ -notmatch '^\s*(host|allow_http)\s*=' })
            while ($kept.Count -gt 0 -and $kept[-1] -eq '') { $kept = @($kept | Select-Object -First ($kept.Count - 1)) }
        }
        $body = ((@($lines) + @($kept)) -join "`n") + "`n"
        # Written beside it, then renamed over it: never half a file.
        $tmpCfg = "$file.tmp-" + [System.Guid]::NewGuid().ToString('N')
        $utf8 = New-Object System.Text.UTF8Encoding($false)
        [System.IO.File]::WriteAllText($tmpCfg, $body, $utf8)
        if (Test-Path -LiteralPath $file) {
            # [NullString]: a plain $null reaches .NET as "" (an illegal path).
            [System.IO.File]::Replace($tmpCfg, $file, [System.Management.Automation.Language.NullString]::Value)
        } else {
            [System.IO.File]::Move($tmpCfg, $file)
        }
        Write-Host "設定 $file を書きました。"
    }

    function Invoke-GstnInstall {
        if ($PSVersionTable.PSVersion.Major -lt 5) { Stop-Gstn 'Windows PowerShell 5.1 以降で実行してください。' }
        $arch = $env:PROCESSOR_ARCHITEW6432
        if ([string]::IsNullOrEmpty($arch)) { $arch = $env:PROCESSOR_ARCHITECTURE }
        if ($arch -ne 'AMD64' -and $arch -ne 'ARM64') {
            Stop-Gstn "この PC（$arch）向けの gstn はありません。64 ビットの Windows が要ります。"
        }
        # TLS 1.2 for an https server on older .NET defaults.
        [System.Net.ServicePointManager]::SecurityProtocol = [System.Net.ServicePointManager]::SecurityProtocol -bor [System.Net.SecurityProtocolType]::Tls12

        $base = [System.Uri]$GstnBase
        $allowHttp = ($base.Scheme -eq 'http') -and -not (Test-GstnLoopback $base)
        Write-Host "GitStation の CLI（gstn）を $GstnBase からインストールします。"
        if ($allowHttp) {
            Write-GstnWarn "このサーバーは暗号化されていない http:// です。トークンと git のパスワードが平文でネットワークを流れます。試験用のサーバーだけで使ってください（config.toml に allow_http = true を書きます）。"
        }
        if (-not [string]::IsNullOrEmpty($env:GSTN_HOST) -and $env:GSTN_HOST.TrimEnd('/') -ne $GstnBase) {
            Write-GstnWarn "環境変数 GSTN_HOST（$env:GSTN_HOST）が設定されています。gstn は config.toml より GSTN_HOST を優先します。"
        }

        if (-not [string]::IsNullOrEmpty($env:GSTN_TOKEN)) {
            Write-GstnWarn '環境変数 GSTN_TOKEN が設定されています。gstn は保存したトークンより GSTN_TOKEN を優先します。要らなければ消してください。'
        }

        Read-GstnToken

        Write-GstnStep '配布されている gstn を確かめています'
        $list = Invoke-GstnWeb '/api/v1/clients' $null
        try {
            $items = @(($list.Content | ConvertFrom-Json).items)
        } catch {
            Stop-Gstn 'サーバーの一覧（/api/v1/clients）を読めませんでした。管理者に連絡してください。'
        }
        $entry = $items | Where-Object { $_.name -eq 'gstn' -and $_.target -eq $GstnTarget } | Select-Object -First 1
        if ($null -eq $entry) { Stop-Gstn 'このサーバーは Windows 版の gstn を配布していません。管理者に連絡してください。' }
        $expected = ([string]$entry.sha256).ToLowerInvariant()
        if ($expected -notmatch '^[0-9a-f]{64}$') { Stop-Gstn 'サーバーの一覧の SHA-256 の形が違います。管理者に連絡してください。' }
        $downloadPath = [string]$entry.download_path
        if ($downloadPath -notmatch '^/api/v1/clients/gstn/[a-z0-9_-]+/binary$') {
            Stop-Gstn 'サーバーの一覧のダウンロード先の形が違います。管理者に連絡してください。'
        }

        $installDir = Join-Path $env:LOCALAPPDATA 'Programs\gstn'
        $createdDir = $false
        if (-not (Test-Path -LiteralPath $installDir)) {
            New-Item -ItemType Directory -Path $installDir | Out-Null
            $createdDir = $true
        }
        $exe = Join-Path $installDir 'gstn.exe'
        $tmp = Join-Path $installDir ('gstn.exe.download-' + [System.Guid]::NewGuid().ToString('N'))
        $installed = $false
        try {
            Write-GstnStep "gstn $($entry.version) をダウンロードしています"
            $resp = Invoke-GstnWeb $downloadPath @{ OutFile = $tmp; PassThru = $true }
            $header = Get-GstnHeader $resp 'X-Checksum-Sha256'
            if ([string]::IsNullOrEmpty($header)) { Stop-Gstn 'ダウンロードの応答に X-Checksum-Sha256 がありません。インストールを止めました。' }
            $actual = (Get-FileHash -LiteralPath $tmp -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($actual -ne $expected -or $header.Trim().ToLowerInvariant() -ne $expected) {
                Stop-Gstn "ダウンロードしたファイルの SHA-256 が一致しません（一覧 $expected、ヘッダー $header、ファイル $actual）。壊れたか差し替えられたおそれがあるため、何もインストールしていません。"
            }
            if ((Get-Item -LiteralPath $tmp).Length -ne [long]$entry.size) {
                Stop-Gstn 'ダウンロードしたファイルの大きさが一覧と違います。何もインストールしていません。'
            }
            Write-Host "SHA-256 を確かめました: $actual"
            if (Test-Path -LiteralPath $exe) {
                # A fresh name: an earlier .old may still be locked by a running gstn.
                $old = "$exe.old-" + [System.Guid]::NewGuid().ToString('N')
                try {
                    [System.IO.File]::Replace($tmp, $exe, $old)
                } catch {
                    Stop-Gstn "今の $exe を置き換えられませんでした（gstn が動いていないか確かめてください）: $($_.Exception.Message)"
                }
                Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
                Write-Host "$exe を新しい版に置き換えました。"
            } else {
                [System.IO.File]::Move($tmp, $exe)
                Write-Host "$exe に置きました。"
            }
            $installed = $true
        } finally {
            if (Test-Path -LiteralPath $tmp) { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue }
            if (-not $installed -and $createdDir) { Remove-Item -LiteralPath $installDir -Recurse -Force -ErrorAction SilentlyContinue }
        }

        Write-GstnStep 'PATH を確かめています'
        Add-GstnUserPath $installDir

        Write-GstnStep '設定を書いています'
        $configDir = $env:GSTN_CONFIG_DIR
        if ([string]::IsNullOrEmpty($configDir)) { $configDir = Join-Path $env:APPDATA 'gstn' }
        if (-not (Test-Path -LiteralPath $configDir)) { New-Item -ItemType Directory -Path $configDir | Out-Null }
        Write-GstnConfig $configDir $allowHttp

        Write-GstnStep 'ログインしています'
        # The token reaches gstn on stdin only (never an argument, never a file).
        $state.Token | & $exe auth login --with-token
        if ($LASTEXITCODE -ne 0) { Stop-Gstn "gstn auth login が失敗しました（終了コード $LASTEXITCODE）。上のメッセージを確かめてください。" }
        $state.Token = $null

        Write-GstnStep 'git の設定をしています'
        if ($null -eq (Get-Command git -ErrorAction SilentlyContinue)) {
            Write-GstnWarn 'git が見つかりません。Git for Windows を入れてから gstn auth git-credential --install を実行してください。'
        } else {
            & $exe auth git-credential --install
            if ($LASTEXITCODE -ne 0) { Stop-Gstn "gstn auth git-credential --install が失敗しました（終了コード $LASTEXITCODE）。" }
        }

        Write-GstnStep '状態'
        & $exe auth status
        if ($LASTEXITCODE -ne 0) { Stop-Gstn "gstn auth status が失敗しました（終了コード $LASTEXITCODE）。" }

        Write-GstnStep 'この PC を GitStation に接続しています（gstn setup）'
        & $exe setup
        if ($LASTEXITCODE -ne 0) {
            Write-GstnWarn "この PC の接続（gstn setup）が終わりませんでした（終了コード $LASTEXITCODE）。gstn はインストールできています。あとで gstn setup を実行してください。"
        }
        Write-Host ''
        Write-Host 'gstn のインストールが終わりました。新しいターミナルで gstn --help を試してください。' -ForegroundColor Green
    }

    # A failed web request's error record keeps the request object, and with
    # it the Authorization header; under `iex` $Error is the user's session.
    # Every record added from here on is dropped before returning.
    $errorMark = $null
    if ($Error.Count -gt 0) { $errorMark = $Error[0] }
    $failure = $null
    try {
        Invoke-GstnInstall
    } catch {
        $failure = $_.Exception.Message
    } finally {
        $state.Token = $null
        while ($Error.Count -gt 0 -and -not [object]::ReferenceEquals($Error[0], $errorMark)) { $Error.RemoveAt(0) }
        [System.GC]::Collect()
    }
    if ($null -ne $failure) {
        Write-Host "gstn をインストールできませんでした: $failure" -ForegroundColor Red
        if ($PSCommandPath) { exit 1 }
        # Run through `irm | iex`: `exit` would close the user's window.
        throw 'gstn のインストールに失敗しました。'
    }
}
