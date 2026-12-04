# Runbook: pc-connection（PC の接続 — gstn setup / 自動更新 / Claude Code / プロジェクトの推定）

計画 24・ADR-0044。PC で 1 回 `gstn setup` をすれば、gstn・git・Claude Code（`gstn mcp`）がつながり、トークンは自動で更新される。
この runbook は利用者の PC 側の問題（FG-CLI-0010〜0018）と、サーバー側の接続の問題（FG-AUTH-0033〜0036、FG-WEB-0010）を扱う。
トークンの再利用の検出（FG-AUTH-0035、alert）は runbook `device-token-reuse`。

## Trigger

- 利用者が `gstn doctor` を実行して FG-CLI-0018（どれかの確認が `fail`）になった。
- `gstn setup` が FG-CLI-0010、自動更新が FG-CLI-0011 の警告、`gstn mcp` が FG-CLI-0016、プロジェクトの推定が FG-CLI-0012〜0014、
  `gstn project kanflow` が FG-CLI-0017、MCP の登録が FG-CLI-0015 の警告。
- サーバーのログに FG-AUTH-0033（コードが無効）・0034（更新を断った）・0036（2 度目の確認が要る）、FG-WEB-0010（回数の制限）。

## Impact

- その PC の gstn / git / Claude Code だけが使えない（ほかの PC・ほかの人には影響しない）。
- FG-CLI-0016: Claude Code は GitStation の道具を使えない。人のトークンでエージェントを動かさないための止めどころ（ADR-0017）なので、
  回避で人のトークンを渡さない（`GSTN_MCP_ALLOW_PERSONAL=1` は本人が意図して自分として動かすときだけ）。

## 仕組み（診断の前提）

| いつ | 何が起きるか |
|---|---|
| `gstn setup`（PC で 1 回） | 127.0.0.1 の空いたポートで待ち、ブラウザで `/-/connect` を開く → 本人（Keycloak の SSO）が「接続する」を 1 回押す → `http://127.0.0.1:<port>/callback?code=…&state=…` に戻る → gstn が code と PKCE の verifier を一度だけ交換（5 分）。ブラウザが無い（SSH 越し）ときは `gstn setup --device-code`: 8 文字のコードを別の PC のブラウザの `/-/connect/device` で承認（10 分、5 秒ごとの問い合わせ） |
| 保存 | gstn/git 用（キー `<host>`）と Claude Code 用（キー `<host>#agent`、is_agent）の 2 つのトークン（90 日）を OS の資格情報ストアへ。期限は gstn の設定フォルダーの `devices.toml`（秘密は無い）。git の資格情報ヘルパーを設定し、`claude mcp add --scope user gitstation -- <gstn> mcp` を 1 回実行 |
| 更新 | 使うときに残りが 13 日を切っていれば置き換え（`POST /api/v1/user/device-token/rotate`）。同時に 1 つの gstn だけ（設定フォルダーの `.renew.lock`）。古いトークンは新しいトークンの初めての使用か 24 時間で失効 |
| `gstn mcp` のトークン | 保存した `<host>#agent` → 環境変数 `GSTN_AGENT_TOKEN`（`is_agent` を確かめる）→ どちらも無ければ FG-CLI-0016。`GSTN_TOKEN` は `GSTN_MCP_ALLOW_PERSONAL=1` のときだけ |
| プロジェクトの推定 | `--project` / `project_id` が無いとき、今のフォルダー（`GSTN_REPO_DIR`）の `git remote get-url origin` が設定したサーバーの HTTP(S) のクローン URL（ホストとポートが一致）なら、そのパスのプロジェクト。SSH の origin は推定しない。ホームフォルダーより上の `.git` は拾わない |
| Kanflow のプロジェクト | `gstn project kanflow`: GitStation のプロジェクトの kanflow の結びつけ（`integration-binding`）。エージェントモデルの `kanflow.js` は `.kanflow.json` が無いときにこれを使う |

## Diagnose（読み取りのみ）

1. 利用者に `gstn doctor`（または `gstn doctor --json`）を実行してもらう。何も変えない（更新も登録もしない）。確認ごとの対処:

   | 確認 | fail / warn のとき |
   |---|---|
   | `host` | 設定が読めない（FG-CLI-0005）: runbook `config-invalid` |
   | `personal_token` / `agent_token` | 無い・期限切れ・更新を断られた（`needs_setup`、FG-CLI-0011）→ `gstn setup` をやり直す。「not by gstn setup」は `auth login` で入れたトークン（自動更新されない） |
   | `environment` | `GSTN_TOKEN` / `GSTN_AGENT_TOKEN` が残っている。環境のトークンは更新されない。`gstn setup` の後でユーザー環境変数から消す |
   | `server` | サーバーが gstn/git のトークンを断った（FG-AUTH-0001: 失効・期限切れ、PC の取り消し）か、届かない（FG-CLI-0003）→ 下の 3. |
   | `agent_server` | Claude Code のトークンが断られた、または人のトークン（FG-CLI-0016）→ `gstn setup` |
   | `mcp` | Claude Code（`claude`）が無い、または `gitstation` が未登録 → 表示されたコマンドを実行するか `gstn setup`。Windows で npm 版の `claude.cmd` しか無いときは `GSTN_CLAUDE_BIN` に `claude.exe` のパス（gstn はシェルを通さない） |
   | `origin` | このフォルダーからプロジェクトを決められない（FG-CLI-0012〜0014）→ 下の 4. |

2. **`gstn setup` の失敗（FG-CLI-0010）**: エラーの `reason` を見る。
   - `callback_timeout`: ブラウザで「接続する」が押されなかった、またはブラウザが別の PC で開いた。もう一度、または `--device-code`。
   - `listen_failed`: 127.0.0.1 で待てない（セキュリティソフトなど）→ `--device-code`。
   - `access_denied`: 画面で「キャンセル」した、またはデバイスコードを断った。
   - `expired_token`: デバイスコードの 10 分を過ぎた。
   - サーバーが古い（計画 24 より前で `/api/v1/device-connections` が無い）: 404。下の「古いサーバー」。
3. **サーバー側**（ログを `request_id` で引く。トークンの値はログに出ない）:
   - FG-AUTH-0033（`reason`）: `pkce_mismatch` / `redirect_mismatch` / `too_many_attempts` はコードの横取りや別の gstn の可能性。
     1 回なら `gstn setup` のやり直しで足りる。繰り返すなら同じ PC のほかのプロセスを疑う（ADR-0044 Risks）。
   - FG-AUTH-0034 `already_replaced`: PC が更新の答えを失った。gstn はもう試さない。古いトークンは 24 時間使えるので、その間に
     `gstn setup`。`device_revoked`: PC の接続が外された（設定の「接続している PC」）→ `gstn setup`。
   - FG-AUTH-0036 `address_mismatch` / `address_unknown`: デバイスコードの承認で、PC と承認したブラウザのアドレスが違う、または不明。
     画面の確認の印を付ければ承認できる。**全員が `address_unknown` になる**ときは、リバースプロキシの後ろで
     `server.trusted_proxies` が設定されていない（下の「trusted_proxies」）。
   - FG-WEB-0010（`Retry-After`）: 接続の開始はアドレスごとに 1 分 20 回、トークンの要求（問い合わせと交換）は 1 分 120 回。
     プロキシの後ろで全員が 1 つのアドレスに数えられていないかを見る。
   - PC とトークンの状態:

     ```sql
     SELECT id, name, created_at, last_seen_at, revoked_at FROM forge.devices WHERE user_id = <user_id> ORDER BY id;
     SELECT id, device_id, is_agent, replaces_token_id, expires_at, last_used_at, revoked_at, revoked_reason
     FROM forge.tokens WHERE device_id = <device_id> ORDER BY id;
     ```

4. **プロジェクトの推定（FG-CLI-0012〜0014）**: 利用者のフォルダーで `git remote get-url origin` と `gstn auth status`（host）を比べる。
   - 0012 `not_a_git_repository` / `no_origin`: clone の外、または origin が無い。`--project` か `GSTN_REPO_DIR`。
   - 0013 `other_host`: origin が別のサーバー（ポートも比べる）。`ssh_remote`: SSH の origin は推定しない（gstn はサーバーの SSH ポートを
     知らない）→ `--project <id>`、または HTTP(S) の URL を origin にする。
   - 0014 `not_found` / `not_a_project`: そのパスにプロジェクトが無いか見えない、またはグループ。`gstn namespace resolve <path>`。
5. **Kanflow のプロジェクト（FG-CLI-0017）**: `gstn integration-binding list --project <id>`。`not_linked` は結びつけが無い、
   `ambiguous` は kanflow の結びつけが複数あり、どれもコードのリポジトリ（`resolves_work_items`）でない。

## Mitigate

すべて利用者自身の操作（管理者の書き込みは不要）:

1. `gstn setup`（ブラウザが無ければ `gstn setup --device-code`）。何度実行してもよい（MCP の登録は 1 つだけ残る）。
2. 環境変数 `GSTN_TOKEN` / `GSTN_AGENT_TOKEN` をユーザー環境から消し、Claude Code を再起動する。
3. プロジェクトを決められないリポジトリでは `--project <id>`（MCP の道具では `project_id`）を明示する。
4. Kanflow の結びつけが無い: プロジェクトの Maintainer が結びつける（`gstn integration-binding set …` または Kanflow の登録画面）、
   またはリポジトリの `.kanflow.json` に `{"projectId": "<Kanflow の id>"}`。

サーバー側の変更は承認が要る:

5. **trusted_proxies**: リバースプロキシ（nginx）の後ろで動かすときだけ、`forge.toml` の `server.trusted_proxies` にプロキシのアドレス
   （例 `"127.0.0.1, ::1"`）を入れて再起動する。nginx は `X-Forwarded-For` を `$remote_addr` で置き換える（`ops/linux/nginx/gitstation.conf`）。
   プロキシを使わないのに入れない（`X-Forwarded-For` を偽れるようになる）。手順は runbook `linux-install`・`connections`。
   `[MUTATING — needs approval]`（ロールバック: 行を消して再起動）
6. 紛失した PC: 持ち主が設定の「接続している PC」で「この PC の接続を外す」（`gstn device revoke <id> --yes` でも同じ）。その PC の
   トークンはすべて失効する。持ち主がいないときは runbook `user-offboarding`。`[MUTATING — needs approval]`

### 古いサーバー（計画 24 より前）

`/api/v1/device-connections` が無いサーバーでは `gstn setup` が使えない。そのときだけ従来の方法:
画面で作ったトークンを `gstn auth login --with-token`（標準入力）で保存し、Claude Code 用には is_agent で発行したトークンを
ユーザー環境変数 `GSTN_AGENT_TOKEN` に入れて `claude mcp add --scope user gitstation -- gstn mcp`。どちらも自動更新されない。

## Verify

- `gstn doctor` が FG-CLI-0018 にならない（`fail` が無い）。`personal_token` と `agent_token` が `ok` で期限が出る。
- Claude Code で GitStation の道具が答える（`project_id` を省いた呼び出しの結果に `inferred_project` が付く）。
- `gstn project kanflow` が Kanflow のプロジェクトを答える（結びつけがあるプロジェクトで）。

## Escalate

- `gstn setup` が同じ `reason` で繰り返し失敗し、上の対処で直らない: 開発者へ（`gstn setup --json` の stderr のエラーと `request_id`）。
- FG-AUTH-0033 `pkce_mismatch` / `redirect_mismatch` が同じ人・別の人で繰り返す、または FG-AUTH-0035: セキュリティ担当へ（runbook `device-token-reuse`）。
