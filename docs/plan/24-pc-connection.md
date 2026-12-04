# 計画 24 — Claude Code と GitStation の接続を「PC で 1 回」に

作成 2026-12-04。依頼: 「Claude Code と GitStation の同期設定が難しい。セットアップの bat を使ったトークン設定で、リポジトリが変わると難しい」。

## 1. 今の問題

- 接続の設定画面 `tools/connection-setup/`（`start.cmd`）が各ワークスペースにコピーされている（D:\APP に 7 つ）。
- リポジトリごとに `.mcp.json` の `gitstation` と `.kanflow.json` が要る。gstn は今のリポジトリから GitStation のプロジェクトを
  決められず、`--project <id>` が毎回要る。
- トークンは画面で作ってコピーし、貼る。

## 2. 決定（利用者、2026-12-04）

1. 範囲は全部（下の P0〜P6）。
2. ブラウザの承認で作るトークンは 90 日。gstn が残り 14 日を切ったら自動で更新する。
3. 次の 3 点は推奨どおり（違えば利用者が言う）:
   - 更新で古いトークンを無効にするのは、新しいトークンが初めて使われたとき（使われなくても 24 時間で失効）。
   - KANFLOW_TOKEN は今の環境変数のまま。`gstn setup` が無いときだけ聞き、`/api/v1/me` で確かめて保存する。
   - 既存のワークスペースの `.mcp.json` の `gitstation` は、gstn が書き換えず、エージェントモデル側のテンプレートを変えるコミットで消す
     （残っていても害は無い。`GSTN_AGENT_TOKEN` 環境変数の削除は `gstn setup` が提案する）。
4. **承認は「ブラウザで押すだけ」**（利用者、2026-12-04）: 本人の確認は Keycloak の SSO（IoT プラットフォームのポータルと同じログイン）。
   `gstn setup` は 127.0.0.1 で待ち、同じ PC のブラウザで GitStation の「この PC を接続」を開く。「接続する」を 1 回押すと
   127.0.0.1 へ戻り（state と PKCE）、gstn がトークンを受け取る。コードの見比べもポーリングも無い。RFC 8628 のコード方式は、
   ブラウザの無いセッション（SSH 越し）のときだけ使う。git / gstn が毎回使うのは GitStation の 90 日のトークン（Keycloak の
   トークンは数分で切れるので git の認証には使わない）。

## 3. 形

| いつ | すること |
|---|---|
| PC で 1 回 | `gstn setup`（1 行インストーラーの最後からも呼ぶ）: コードを表示してブラウザで GitStation の「この PC を接続」を開く → 本人が承認 → gstn がポーリングして、gstn / git 用と Claude Code 用の 2 つのトークンを OS の資格情報ストアに保存。Claude Code には `claude mcp add --scope user gitstation -- gstn mcp` で一度だけ登録 |
| リポジトリが変わったとき | 何もしない。gstn と `gstn mcp` は `git remote get-url origin` から GitStation のプロジェクトを決める（明示の `--project` が優先、決められなければエラーで推測しない）。Kanflow のプロジェクトは GitStation のプロジェクトの結びつけから決まる |

- **主はブラウザのループバック**（利用者の決定 2026-12-04、ADR-0044）: `gstn setup` が `127.0.0.1:<ポート>` で待ち、
  `/-/connect?redirect_port=…&state=…&code_challenge=…`（PKCE S256）を開く → Keycloak の SSO でサインイン済みの本人が「接続する」を 1 回
  押す → `http://127.0.0.1:<ポート>/callback?code=…&state=…` に戻る → gstn が code と code_verifier を一度だけ交換（5 分）。
- 予備（ローカルのブラウザが無いとき）: RFC 8628 のデバイス認可（user_code 8 文字、device_code 256 bit をハッシュで保存、10 分、ポーリング 5 秒と `slow_down`）。
  承認はブラウザのセッションの本人だけ（トークンからは不可）。承認画面に PC 名・要求元 IP・コードを出し、IP が違えば警告する。
- トークンは PC（`forge.devices`）に結びつく。更新は「同じ PC・同じスコープ・同じ is_agent で置き換える」ことで、トークンからの
  トークンの発行ではない（ADR-0019 Amendment）。ユーザー設定に「接続している PC」と「この PC の接続を外す」。

## 4. 段階

| 段階 | 内容 |
|---|---|
| P0 | ADR「PC の接続（デバイス認可）」、ADR-0019 Amendment |
| P1 | マイグレーション 1 本（`devices`、`device_authorizations`、`tokens.device_id`・`replaces_token_id`）と forge-db / forge-hosting |
| P2 | ルート・authz の表・エラー（FG-AUTH-0033〜0036）・監査・メトリクス |
| P3 | 画面 `/-/connect` と「接続している PC」、i18n（ja / en / id） |
| P4 | `gstn setup` と自動更新（FG-CLI-0010・0011）、インストーラーから呼ぶ |
| P5 | MCP の user スコープ登録、`git remote` からのプロジェクトの推定（FG-CLI-0012〜0015）、ツールの project を省略可能に。`gstn mcp` が Claude Code 用トークン（`<host>#agent`）を使い、使うときに自動更新する（P4 は保存と `gstn auth rotate` だけ。更新の仕組み `setup::renew_if_due(Slot::Agent)` は P4 にある） |
| P6 | `gstn project kanflow`、エージェントモデル側の `kanflow.js` と connection-setup の切り替え（先にコミット）、runbook `pc-connection`、doctor |
