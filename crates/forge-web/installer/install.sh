#!/bin/sh
# GitStation CLI (gstn) installer for Linux x86_64 (ADR-0042, runbook cli-distribution).
#
#   curl -fsSL __GSTN_BASE_URL__/-/gstn/install.sh | sh
#
# POSIX sh, no root. What it does:
#   1. asks for an access token (read_api) on the terminal without echoing
#      it; the token is never written to disk and never passed as a
#      command-line argument (curl reads its header from stdin);
#   2. downloads gstn and checks its SHA-256 against the server's list and the
#      X-Checksum-Sha256 header; on a mismatch nothing is installed;
#   3. installs it to ~/.local/bin/gstn (re-running updates it) and adds
#      ~/.local/bin to PATH in ~/.profile when missing;
#   4. writes ~/.config/gstn/config.toml with this server's URL (an existing
#      file pointing elsewhere is kept as a backup);
#   5. signs in (`gstn auth login --with-token` on stdin), sets up git
#      (`gstn auth git-credential --install`) and shows `gstn auth status`;
#   6. connects this PC (`gstn setup`, plan 24; without a display it shows a
#      code to approve in a browser elsewhere). A failure here leaves gstn
#      installed and says to run `gstn setup` later.
# The server wrote its public base URL below; this file holds no secret.

set -eu

GSTN_BASE='__GSTN_BASE_URL__'
GSTN_TARGET='linux-x86_64'
gstn_tok=''
WORK=''
TTY_SAVED=''

say() { printf '==> %s\n' "$*"; }
warn() { printf '警告: %s\n' "$*" >&2; }
fail() {
    printf 'gstn をインストールできませんでした: %s\n' "$*" >&2
    exit 1
}

cleanup() {
    gstn_tok=''
    if [ -n "$TTY_SAVED" ]; then stty "$TTY_SAVED" </dev/tty 2>/dev/null || true; fi
    if [ -n "$WORK" ] && [ -d "$WORK" ]; then rm -rf "$WORK"; fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

need() {
    command -v "$1" >/dev/null 2>&1 || fail "$1 が見つかりません。$1 を入れてから、もう一度実行してください。"
}

is_loopback() {
    case "$1" in
        http://localhost | http://localhost:* | http://127.* | 'http://[::1]' | 'http://[::1]:'*) return 0 ;;
        *) return 1 ;;
    esac
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d' ' -f1
    else
        fail 'sha256sum も shasum も見つかりません（coreutils を入れてください）。'
    fi
}

# curl with the token header read from stdin: the token never appears in
# the process list. A redirect is never followed (curl without -L).
api() {
    printf 'header = "Authorization: Bearer %s"\n' "$gstn_tok" |
        curl -q --config - --silent --show-error --proto '=http,https' \
            --connect-timeout 10 --max-time 600 "$@"
}

http_reason() {
    case "$1" in
        401) echo 'HTTP 401: トークンが正しくないか、期限が切れています。画面で新しいトークンを作ってください。' ;;
        403) echo 'HTTP 403: トークンに read_api のスコープがありません。read_api を付けたトークンを作ってください。' ;;
        404) echo 'HTTP 404: このサーバーは Linux 版の gstn を配布していません。管理者に連絡してください。' ;;
        000) echo "サーバーに接続できませんでした。ネットワークと URL $GSTN_BASE を確かめてください。" ;;
        *) echo "HTTP $1: サーバーが要求を断りました。時間をおいて試すか、管理者に連絡してください。" ;;
    esac
}

read_token() {
    [ -r /dev/tty ] || fail 'トークンを読み取る端末がありません。対話のできる端末で実行してください。'
    printf '\nGitStation の画面（設定 → アクセストークン）で、read_api のスコープを付けたトークンを作ってください。\n' >/dev/tty
    printf '入力した文字は画面に出ません。トークンはこのスクリプトでは保存しません（gstn が OS の保管庫に保存します）。\n' >/dev/tty
    printf 'トークンを貼り付けて Enter: ' >/dev/tty
    TTY_SAVED=$(stty -g </dev/tty 2>/dev/null || true)
    stty -echo </dev/tty 2>/dev/null || fail '端末の表示を止められませんでした。'
    IFS= read -r gstn_tok </dev/tty || gstn_tok=''
    stty "$TTY_SAVED" </dev/tty 2>/dev/null || stty echo </dev/tty 2>/dev/null || true
    TTY_SAVED=''
    printf '\n' >/dev/tty
    gstn_tok=$(printf '%s' "$gstn_tok" | tr -d '[:space:]')
    [ -n "$gstn_tok" ] || fail 'トークンが入力されませんでした。'
    printf '%s' "$gstn_tok" | grep -Eq '^fgp_[0-9a-f]{16}_[0-9a-f]{64}$' ||
        fail 'トークンの形が違います（fgp_ で始まる文字列をそのまま貼り付けてください）。'
}

write_config() {
    dir=$1
    allow=$2
    file="$dir/config.toml"
    if [ -f "$file" ]; then
        old_host=$(sed -n 's/^[[:space:]]*host[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$file" | head -n 1 | sed 's:/*$::')
        has_allow=no
        if grep -Eq '^[[:space:]]*allow_http[[:space:]]*=[[:space:]]*true[[:space:]]*$' "$file"; then has_allow=yes; fi
        if [ "$old_host" = "$GSTN_BASE" ] && { [ "$has_allow" = yes ] || [ "$allow" = no ]; }; then
            echo "設定 $file はこのサーバーを指しています。そのまま使います。"
            return 0
        fi
        backup="$file.bak-$(date +%Y%m%d%H%M%S)"
        cp -p "$file" "$backup"
        if [ -n "$old_host" ] && [ "$old_host" != "$GSTN_BASE" ]; then
            warn "設定 $file は別のサーバー（$old_host）を指していました。このサーバー（$GSTN_BASE）に書き換えます。元の設定は $backup に残しました。"
        else
            echo "設定 $file を書き直します。元の設定は $backup に残しました。"
        fi
    fi
    tmp_cfg="$file.tmp.$$"
    {
        echo "host = \"$GSTN_BASE\""
        if [ "$allow" = yes ]; then echo 'allow_http = true'; fi
        if [ -f "$file" ]; then
            # Keep every other setting (ca_file, timeouts, [update]); host and
            # allow_http go first, before any table.
            grep -Ev '^[[:space:]]*(host|allow_http)[[:space:]]*=' "$file" || true
        else
            echo '# gstn の設定（GitStation のインストーラーが書きました）。'
        fi
    } >"$tmp_cfg"
    mv -f "$tmp_cfg" "$file"
    echo "設定 $file を書きました。"
}

main() {
    [ "$(uname -s)" = Linux ] || fail 'このスクリプトは Linux 用です。Windows では PowerShell の install.ps1 を使ってください。'
    case "$(uname -m)" in
        x86_64 | amd64) ;;
        *) fail "この PC（$(uname -m)）向けの gstn はありません。x86_64 の Linux が要ります。" ;;
    esac
    need curl
    need uname
    [ -n "${HOME:-}" ] || fail 'HOME が設定されていません。'

    allow=no
    case "$GSTN_BASE" in
        http://*)
            if ! is_loopback "$GSTN_BASE"; then
                allow=yes
            fi
            ;;
    esac
    echo "GitStation の CLI（gstn）を $GSTN_BASE からインストールします。"
    if [ "$allow" = yes ]; then
        warn "このサーバーは暗号化されていない http:// です。トークンと git のパスワードが平文でネットワークを流れます。試験用のサーバーだけで使ってください（config.toml に allow_http = true を書きます）。"
    fi
    if [ -n "${GSTN_HOST:-}" ] && [ "${GSTN_HOST%/}" != "$GSTN_BASE" ]; then
        warn "環境変数 GSTN_HOST（$GSTN_HOST）が設定されています。gstn は config.toml より GSTN_HOST を優先します。"
    fi
    if [ -n "${GSTN_TOKEN:-}" ]; then
        warn '環境変数 GSTN_TOKEN が設定されています。gstn は保存したトークンより GSTN_TOKEN を優先します。要らなければ消してください（このスクリプトの中では使いません）。'
        unset GSTN_TOKEN
    fi

    read_token

    bin_dir="$HOME/.local/bin"
    mkdir -p "$bin_dir"
    WORK=$(mktemp -d "$bin_dir/.gstn-install.XXXXXX")
    chmod 700 "$WORK"

    say '配布されている gstn を確かめています'
    code=$(api --output "$WORK/clients.json" --write-out '%{http_code}' "$GSTN_BASE/api/v1/clients" 2>/dev/null) || true
    [ "$code" = 200 ] || fail "$(http_reason "${code:-000}")"
    entry=$(tr -d '\n\r' <"$WORK/clients.json" | sed 's/},{/}\n{/g' | grep "\"target\":\"$GSTN_TARGET\"" | head -n 1) || true
    [ -n "$entry" ] || fail 'このサーバーは Linux 版の gstn を配布していません。管理者に連絡してください。'
    expected=$(printf '%s' "$entry" | sed -n 's/.*"sha256":"\([0-9a-f]\{64\}\)".*/\1/p')
    [ -n "$expected" ] || fail 'サーバーの一覧の SHA-256 の形が違います。管理者に連絡してください。'
    size=$(printf '%s' "$entry" | sed -n 's/.*"size":\([0-9][0-9]*\).*/\1/p')
    version=$(printf '%s' "$entry" | sed -n 's/.*"version":"\([A-Za-z0-9._+-]*\)".*/\1/p')
    path=$(printf '%s' "$entry" | sed -n 's|.*"download_path":"\(/api/v1/clients/gstn/[a-z0-9_-]*/binary\)".*|\1|p')
    [ -n "$path" ] || fail 'サーバーの一覧のダウンロード先の形が違います。管理者に連絡してください。'

    say "gstn $version をダウンロードしています"
    code=$(api --output "$WORK/gstn" --dump-header "$WORK/headers" --write-out '%{http_code}' "$GSTN_BASE$path" 2>/dev/null) || true
    [ "$code" = 200 ] || fail "$(http_reason "${code:-000}")"
    header=$(tr -d '\r' <"$WORK/headers" | sed -n 's/^[Xx]-[Cc]hecksum-[Ss]ha256:[[:space:]]*\([0-9a-fA-F]*\).*/\1/p' | tail -n 1 | tr 'A-F' 'a-f')
    [ -n "$header" ] || fail 'ダウンロードの応答に X-Checksum-Sha256 がありません。インストールを止めました。'
    actual=$(sha256_of "$WORK/gstn")
    if [ "$actual" != "$expected" ] || [ "$header" != "$expected" ]; then
        fail "ダウンロードしたファイルの SHA-256 が一致しません（一覧 $expected、ヘッダー $header、ファイル $actual）。壊れたか差し替えられたおそれがあるため、何もインストールしていません。"
    fi
    actual_size=$(wc -c <"$WORK/gstn" | tr -d ' ')
    if [ -n "$size" ] && [ "$actual_size" != "$size" ]; then
        fail 'ダウンロードしたファイルの大きさが一覧と違います。何もインストールしていません。'
    fi
    echo "SHA-256 を確かめました: $actual"
    chmod 755 "$WORK/gstn"
    # Same directory, so the rename replaces the old binary atomically.
    mv -f "$WORK/gstn" "$bin_dir/gstn"
    exe="$bin_dir/gstn"
    echo "$exe に置きました。"

    say 'PATH を確かめています'
    case ":${PATH:-}:" in
        *":$bin_dir:"*) ;;
        *)
            profile="$HOME/.profile"
            if ! grep -qs 'gstn installer: PATH' "$profile"; then
                printf '\n# gstn installer: PATH\nexport PATH="$HOME/.local/bin:$PATH"\n' >>"$profile"
                echo "$profile に PATH の設定を足しました（次にログインしたときから有効です）。"
            fi
            PATH="$bin_dir:${PATH:-}"
            export PATH
            ;;
    esac

    say '設定を書いています'
    config_dir=${GSTN_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/gstn}
    mkdir -p "$config_dir"
    write_config "$config_dir" "$allow"

    say 'ログインしています'
    # The token reaches gstn on stdin only (never an argument, never a file).
    printf '%s\n' "$gstn_tok" | "$exe" auth login --with-token ||
        fail 'gstn auth login が失敗しました。上のメッセージを確かめてください。'
    gstn_tok=''

    say 'git の設定をしています'
    if command -v git >/dev/null 2>&1; then
        "$exe" auth git-credential --install || fail 'gstn auth git-credential --install が失敗しました。'
    else
        warn 'git が見つかりません。git を入れてから gstn auth git-credential --install を実行してください。'
    fi

    say '状態'
    "$exe" auth status || fail 'gstn auth status が失敗しました。'

    say 'この PC を GitStation に接続しています（gstn setup）'
    "$exe" setup ||
        warn 'この PC の接続（gstn setup）が終わりませんでした。gstn はインストールできています。あとで gstn setup を実行してください。'
    echo
    echo 'gstn のインストールが終わりました。gstn --help を試してください。'
}

main "$@"
