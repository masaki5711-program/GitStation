# ADR-0042: gstn の 1 行インストーラー — 公開のスクリプト、トークンは標準入力だけ

**Date**: 2026-11-30
**Status**: proposed（accepted は `feat/web-gstn-installer` のレビューの後）
**Deciders**: Claude（メンテナー）、利用者

## Context

`gstn` は設定 → アクセストークン →「CLI（gstn）をダウンロード」から配っている（`ClientDownload`、
Runbook `cli-distribution`）。ところがブラウザーでダウンロードした `gstn.exe` には Mark-of-the-Web が付き、
Authenticode の署名がまだないので Microsoft Defender SmartScreen に止められる。さらに CLI なので
ダブルクリックしても何も表示されず、利用者には「動かない」ように見える。PATH・`config.toml`・ログイン・
git の設定も手作業で、非エンジニアを含む利用者の最初の一歩が重い。

## Decision

サーバーが 2 つのスクリプトを配る。

| ルート | 対象 | 利用者が打つもの |
|--------|------|------------------|
| `GET /-/gstn/install.ps1` | Windows PowerShell 5.1 以降（管理者権限なし） | `irm <base>/-/gstn/install.ps1 \| iex` |
| `GET /-/gstn/install.sh` | Linux x86_64（POSIX sh） | `curl -fsSL <base>/-/gstn/install.sh \| sh` |

1. **認可**: 新しい Action `ClientInstallerRead` で、**公開**（`is_public`、匿名も可、スコープなし）。
   権限の表の行は `matrix_rows_clients.rs`（匿名・無効のアカウント・Developer・`read_repository` のトークンが Allow）。
   人の代理（`Forge-Act-As`）は forge-web が公開ルートの前で断る（`FG-AUTH-0003 reason=act_as_not_allowed`）。
   - 公開にする理由: スクリプトは PC がまだ何の資格情報も持たないうちに `irm | iex` / `curl | sh` で取られる
     （トークンを付ける手段がない）。中身は誰に対しても同じテンプレートで、書き込むのはサーバーの公開の
     ベース URL（`web.base_url` のオリジン。利用者が画面を開く URL そのもの）だけ。秘密・DB の内容・内部のパスは
     入らない。SPA のシェル（`WebShell`）と同じ扱い。
   - **バイナリは公開にしない**。スクリプトは利用者にトークン（`read_api`）を聞き、`ClientDownload`
     （`/api/v1/clients` と `/api/v1/clients/gstn/{target}/binary`）でそのトークンを使って取る。
2. **テンプレート**は `crates/forge-web/installer/install.ps1` と `install.sh`（`include_str!`）。プレースホルダー
   `__GSTN_BASE_URL__` をオリジンで置き換え、改行は LF にそろえ、`text/plain; charset=utf-8`、`Cache-Control: no-store`
   で返す。オリジンは `http://` / `https://` の後が `A-Z a-z 0-9 . - : [ ]` だけのときに限って書き込む（引用符・空白・
   `$`・バッククォート・`;` は PowerShell や sh が解釈するため）。ベース URL が無い・安全でないときは
   `500 FG-WEB-0014`（`reason=base_url_unset` / `base_url_unsafe`）。
3. **トークンの扱い**（両方のスクリプトで同じ約束）:
   - 画面に出さずに読む（`Read-Host -AsSecureString` / `/dev/tty` を `stty -echo` で）。
   - **ディスクに書かない、コマンドの引数に渡さない**。ダウンロードは PowerShell の `Invoke-WebRequest` のヘッダー、
     sh では `curl --config -` で標準入力からヘッダーを読ませる（プロセスの一覧に出ない）。ログインは
     `gstn auth login --with-token` の標準入力へ。保存は gstn が OS の保管庫に行う。
   - リダイレクトは追わない（トークンが別のホストへ行かないため）。終わったら変数を消す。
     PowerShell はスクリプト全体を `& { … }` の中で動かし、`$script:` / `$global:` を使わない（`iex` では利用者の
     セッションに残るため）。
4. **改ざんの確かめ**: 一覧の `sha256`、応答の `X-Checksum-Sha256`、ダウンロードしたファイルの SHA-256（と大きさ）が
   すべて一致したときだけ置く。違えば何もインストールしない（一時ファイルを消し、作ったフォルダーも消す）。
5. **置き場所と更新**: Windows は `%LOCALAPPDATA%\Programs\gstn\gstn.exe`（ユーザーの PATH に足す。レジストリの
   `REG_EXPAND_SZ` を保つ）、Linux は `~/.local/bin/gstn`（PATH に無ければ `~/.profile` に 1 行足す）。同じフォルダーの
   一時ファイルから置き換えるので、もう一度実行すると更新になる。`Invoke-WebRequest` で取ったファイルには
   Mark-of-the-Web が付かないので SmartScreen に止められない。
6. **設定**: `config.toml`（`%APPDATA%\gstn\` / `~/.config/gstn/`、`GSTN_CONFIG_DIR` があればそこ）に `host` を書く。
   ベース URL が `http://` でループバックでないときだけ `allow_http = true` を書き、平文で流れることを警告する。
   既にある `config.toml` が別のホストを指していれば、そう伝えて `config.toml.bak-<日時>` に残してから書き換える。
   同じホストならそのまま使う。

## Alternatives Considered

### スクリプトにもトークンを要求する
- **Pros**: 配る面がすべて認証の後ろになる。
- **Cons**: `irm | iex` / `curl | sh` にトークンを渡すにはコマンドの引数か URL に入れるしかなく、履歴・プロセスの一覧・
  プロキシのログに残る。秘密を守るための制限が、秘密を漏らす使い方を強いる。
- **Why not**: スクリプトに守るべき中身が無い（公開のベース URL だけ）。守るべきバイナリとトークンは今まで通り。

### インストーラーの exe / MSI を配る
- **Pros**: ダブルクリックで済む。
- **Cons**: 署名がなければ同じく SmartScreen に止められる。署名の鍵と手順はまだない（Runbook `cli-distribution` の「未対応」）。
- **Why not**: 署名ができるまでは、署名のいらない PowerShell の経路が確実。署名ができたら改めて考える。

### winget / apt のリポジトリ
- **Why not**: 社内・オンプレミスで、外部のリポジトリには頼れない（CLAUDE.md 契約 8）。社内のリポジトリを運用する費用に見合わない。

## Consequences

### Positive
- 1 行で、ダウンロード・照合・PATH・設定・ログイン・git の設定まで終わる。SmartScreen に止められない。
- トークンが引数・ファイル・画面に出ない。

### Negative
- `irm | iex` は「サーバーを信じる」形。サーバー（と TLS）が乗っ取られれば任意のスクリプトが動く。ただし今のバイナリの
  配布も同じサーバーを信じており、守りの強さは変わらない。平文の `http://` の試験サーバーでは途中で書き換えられうる
  （スクリプトとバイナリの両方。警告で伝える）。
- テンプレートの改行や文字コードを崩すと Windows で動かない。テスト（PowerShell の構文解析、`sh -n`）で止める。

### Risks
- マニフェストの署名と Authenticode の署名はまだない（Runbook `cli-distribution` の「未対応」のまま）。
  署名ができたら、スクリプトで署名も確かめる。
- PowerShell 5.1 の `Invoke-RestMethod` は `Content-Type` の `charset` で文字コードを決める。`charset=utf-8` を外すと
  日本語のメッセージが化ける（ルートのテストが `Content-Type` を固定している）。
