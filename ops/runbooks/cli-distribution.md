# Runbook: cli-distribution（FG-WEB-0012 / FG-WEB-0013 / FG-WEB-0014）

GitStation の画面（`/-/cli`。サインインしていなくても開ける。設定 → アクセストークン →
「CLI（gstn）をダウンロード」にも同じものがある）と `GET /api/v1/clients`・`GET /api/v1/clients/gstn/{target}/binary`
で配布する `gstn` の置き場所と、配布できないときの調べ方。

2026-12-07 から（ADR-0042 の Amendment）、2 つの API は**公開**（`ClientDownload`、サインイン不要）。
制限（`DownloadGate`、超えると `429 FG-WEB-0010 route=client_download` と warn のログ `forge.clients.download_limited`）:
クライアントのアドレスごとに 2 つを合わせて 1 分 60 回（`reason=per_client`）、全体で 1 分 600 回（`reason=global`）、
バイナリの同時ダウンロード 8 本（`reason=in_flight`）。
インストールはトークンを使わず、サインインは `gstn setup`（Runbook `pc-connection`）だけ。

**プロキシ（nginx）の後ろでは `server.trusted_proxies` を必ず設定する**（手順は Runbook `linux-install`・`connections`）。
無いと全 PC がプロキシの 1 アドレスに数えられ、`reason=per_client` が `key_class=proxy` で出る。

### 429（`forge.clients.download_limited`）の読み方

| `reason` / `key_class` | 意味と対処 |
|------------------------|------------|
| `per_client` / `proxy` | プロキシの後ろで `trusted_proxies` が無い。設定する（承認が要る設定変更） |
| `per_client` / `client` | 1 台の PC が繰り返している（スクリプトのループなど）。`request_id` から利用者に確かめる |
| `global` | 全体で 1 分 600 回を超えた。一斉の展開なら時間をずらす。心当たりがなければ大量の取得を疑い、アクセスログで送信元を見る |
| `in_flight` | バイナリを同時に 8 本流している。遅い回線が枠を持ち続けていないか、`forge.clients.download_incomplete` と合わせて見る |

## 1 行インストーラー（ADR-0042）

画面の「CLI（gstn）をダウンロード」には、まず次の 1 行が出る（`<base>` は `web.base_url`）。

| 対象 | コマンド | ルート |
|------|----------|--------|
| Windows（PowerShell 5.1 以降、管理者権限なし） | `irm <base>/-/gstn/install.ps1 \| iex` | `GET /-/gstn/install.ps1` |
| Linux x86_64 | `curl -fsSL <base>/-/gstn/install.sh \| sh` | `GET /-/gstn/install.sh` |

- ルートは**公開**（`ClientInstallerRead`。匿名でも同じ中身）。中身はテンプレート
  `crates/forge-web/installer/install.ps1`・`install.sh` に `web.base_url` のオリジンを書き込んだもので、秘密は入らない。
  `text/plain; charset=utf-8`、`Cache-Control: no-store`。
- スクリプトは**トークンを聞かない**。上の `/api/v1/clients` と `.../binary` を匿名で取り、
  一覧の `sha256`・`X-Checksum-Sha256`・ファイルの SHA-256 と大きさが一致したときだけ置く。一致しなければ何も置かない。
  リダイレクトは追わない。
- 置き場所: Windows `%LOCALAPPDATA%\Programs\gstn\gstn.exe`（ユーザーの PATH に追加）、Linux `~/.local/bin/gstn`
  （PATH に無ければ `~/.profile` に 1 行追加）。設定は `%APPDATA%\gstn\config.toml` / `~/.config/gstn/config.toml`
  （`http://` でループバック以外なら `allow_http = true` と警告。別のホストを指す既存の設定は `config.toml.bak-<日時>` に残す）。
  続けて **`gstn setup`**（計画 24、ADR-0044: ブラウザーでこの PC を承認する。これがただ 1 つのサインイン。
  PC 専用のトークン、git の資格情報ヘルパー、Claude Code の MCP までを済ませる）、成功したら `gstn auth status`。
  `gstn setup` が失敗してもインストールは成功のまま、「あとで `gstn setup` を実行する（ブラウザーを開けない PC では
  `gstn setup --device-code`）」と案内する（FG-CLI-0010、Runbook `pc-connection`）。
- もう一度実行すると更新になる（同じフォルダーで置き換える）。
- ブラウザーで直接ダウンロードした `gstn.exe` は、署名がないため SmartScreen に止められることがある。
  `Invoke-WebRequest` で取ったファイルには Mark-of-the-Web が付かないので、1 行インストーラーなら止められない。

### 利用者からの「インストールできない」の調べ方

スクリプトは失敗の理由を日本語で出して、0 以外で終わる（`irm | iex` ではウィンドウを閉じないよう例外で止まる）。

| 出たメッセージ | 原因と対処 |
|----------------|------------|
| `HTTP 429` | 配布の制限に当たった（`FG-WEB-0010 route=client_download`）。1 分待つ。理由はログ `forge.clients.download_limited` の `reason`（上の表） |
| 「サインイン（gstn setup）が終わりませんでした」 | gstn は入っている。承認しなかった・時間切れ・ブラウザーなし。`gstn setup`（ブラウザーなしは `gstn setup --device-code`）をやり直す。Runbook `pc-connection` |
| `HTTP 404` / 「配布していません」 | その対象がイメージに無い（下の FG-WEB-0012 を調べる） |
| 「SHA-256 が一致しません」 | 途中の書き換えか、ファイルが壊れている。何も置いていない。下の FG-WEB-0013 の手順で置き場所を確かめる。`http://` の試験サーバーなら経路も疑う |
| 「置き換えられませんでした」 | `gstn.exe` が動いている。閉じてからもう一度 |
| `irm` 自体が `FG-WEB-0014` | サーバーにベース URL が無い（下の Trigger） |

## 置き場所

| 項目 | 値 |
|------|----|
| ディレクトリ | 設定 `clients.dir`（環境変数 `FORGE_CLIENTS_DIR`、絶対パス）。未設定なら `<forge の実行ファイルのディレクトリ>/../share/forge/clients` |
| 試験サーバーのイメージ | `/usr/local/share/forge/clients`（`ops/gitlab-trial/Dockerfile` のステージ `gstn` が作る。`forge.toml` には書かない） |
| ファイル | `gstn-linux-x86_64`、`gstn-windows-x86_64.exe`、`manifest.json` |
| 対象（target） | `linux-x86_64`、`windows-x86_64` の 2 つだけ。URL の `{target}` はこの名前と照合するだけで、パスとしては使わない |

`manifest.json` はイメージのビルドが書く（サーバーは何もビルドしない）。

```json
{"clients":[{"name":"gstn","target":"linux-x86_64","version":"0.1.0+<commit 12 桁>","sha256":"<64 桁の小文字 16 進>","size":<バイト数>}]}
```

- マニフェストにない対象、ファイルがない対象は一覧に出ない（ダウンロードは 404 `FG-WEB-0012`）。
- ディレクトリかマニフェストがなければ「配布なし」（一覧は空。警告のログ `forge.clients.no_manifest`、`FG-WEB-0012`）。
- マニフェストに対象があるのに 1 つも配れない（すべて欠けている・大きさが違う）ときは、一覧が `500 FG-WEB-0013 reason=nothing_servable`。
- ダウンロードの途中で失敗したとき（読み取りの失敗、1 回の読み取りが 10 秒・全体が 10 分を超えた、ファイルが途中で短くなった）は、
  `forge.clients.download_incomplete`（`reason`、`sent`、`expected`）が 1 回だけ出る。利用者には途中で切れたファイルが届くので、SHA-256 の照合で気づける。
- 起動時のログ `forge.serve.clients_dir` に、使うディレクトリが出る。

## Trigger

- `error_code=FG-WEB-0012`（info）: 配布していない対象を求められた。利用者の操作か、イメージに対象がない。
- `error_code=FG-WEB-0013`（warn）: マニフェストが読めない・形式が違う・ファイルの大きさがマニフェストと違う・読み取りが時間切れ。
- `error_code=FG-WEB-0014`（warn）: インストーラーのスクリプトを作れない。`reason=base_url_unset`（web の状態にベース URL が渡っていない。
  `forge serve` は必ず渡すので、作りの不具合）か `reason=base_url_unsafe`（`web.base_url` のオリジンに使えない文字がある）。
  `script`（`ps1` / `sh`）が付く。`forge.toml` の `web.base_url` と起動時のログを見比べる。直すまでは画面から直接ダウンロードしてもらう。
- ログ `forge.clients.entry_skipped`: 一覧から外した対象（`reason=file_missing` か大きさの不一致）。

## Impact

`gstn` の新規ダウンロードができない。すでに入っている `gstn`、git、画面のほかの機能には影響しない。

## Diagnose（読み取りのみ）

1. ログの `reason`・`target`・`dir` を読む（`rule` はマニフェストのどの規則に反したか: `json`、`name`、`target`、`duplicate_target`、`sha256`、`version`、`size`）。
2. 置き場所を見る（試験サーバー）:

   ```
   docker exec gitstation-trial-serve-1 ls -l /usr/local/share/forge/clients
   docker exec gitstation-trial-serve-1 cat /usr/local/share/forge/clients/manifest.json
   docker exec gitstation-trial-serve-1 sha256sum /usr/local/share/forge/clients/gstn-linux-x86_64
   ```

   コンテナ名は `docker ps` で確かめる。大きさ（`ls -l`）と SHA-256 をマニフェストと比べる。
3. `clients.dir` を設定している環境では、その値と、forge のユーザーがそこを読めるかを確かめる。

## Mitigate（承認が必要）

- パイプラインがビルドしたイメージをデプロイし直す（`deploy:pfs-trial`、Runbook gitlab-trial-deploy）。
  バイナリとマニフェストは同じビルドで一緒に作られる。
- **サーバー上でマニフェストやバイナリを手で書き換えない。** 中身の確かめようがなくなる。
- Windows の対象がイメージにない場合は、ビルドのログ（ステージ `gstn`、`x86_64-pc-windows-gnu`）を見る。

## Verify

```
curl -fsS <base_url>/api/v1/clients
```

で対象が並び、ダウンロードしたファイルの SHA-256 が `X-Checksum-Sha256` と一覧の `sha256` に一致する。

インストーラーは `curl -fsS <base_url>/-/gstn/install.sh | head -n 30` で、`GSTN_BASE='<base_url>'` が入っていること
（`Content-Type: text/plain; charset=utf-8` は `curl -fsSI <base_url>/-/gstn/install.ps1`）。

## 未対応（open）

- マニフェストの署名（Ed25519）と、Windows 版の Authenticode 署名はまだない（1 行インストーラーも SHA-256 の照合だけ。署名ができたらスクリプトでも確かめる）。今は HTTPS と、一覧・ヘッダーの SHA-256 の照合だけで守っている（2026-12-07 からバイナリは公開。秘密ではないため）。
- サーバーは配るときにバイトを読み直して SHA-256 を計算しない（大きさだけ照らし合わせる）。マニフェストとファイルの一致はイメージのビルド（`entry()`）と `build:image` の `ops/gitlab-trial/check-clients.sh` で確かめている。
