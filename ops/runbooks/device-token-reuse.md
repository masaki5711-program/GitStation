# Runbook: device-token-reuse（FG-AUTH-0035）

## Trigger

- `error_code=FG-AUTH-0035` DeviceTokenReuseDetected（alert）: 更新（ローテーション）で置き換えられた PC のトークンが、もう一度使われた（ADR-0044 §5 の再利用の検出）。
  - `reason=replaced_token_rotated`: 新しいトークンが使われた後に、置き換え済みのトークンでもう一度更新しようとした
  - `reason=rotated_token_used`: 新しいトークンの初めての使用で古いトークンが失効してから 60 秒を過ぎて、古いトークンが使われた
- 再利用とみなさないもの（alert にならない）:
  - 新しいトークンがまだ使われていない間の、古いトークンでの 2 度目の更新: FG-AUTH-0034 `already_replaced`（PC が応答を失った。
    PC は取り消さない。古いトークンは新しいトークンの使用か 24 時間まで使える）
  - 古いトークンの失効から 60 秒の内の使用: FG-AUTH-0001 `revoked`（同じ PC で処理中だった要求）
- 検出した時点で、その PC（`device_id`）と PC のトークンはすべて取り消し済み（`revoked_reason = 'device_revoked'`、監査の `device.revoked` 行に `reason = token_reuse`、actor は `system`）。
- `revoke=failed`（`revoke_error` 付き）は、取り消しそのものが失敗して PC がまだ接続されていることを示す。

## Impact

- その PC の gstn と Claude Code は使えなくなる。持ち主は `gstn setup` でつなぎ直す必要がある。
- 同じトークンを 2 か所が持っていた（コピーされた）ことを意味する。説明がつくまで、トークンの漏えいとして扱う（SEV2）。

## Diagnose（読み取りのみ）

1. ログの `context` を読む: `reason`、`token_id`、`device_id`、`user`（トークンの値は出ない）。要求元の IP は監査の
   `device.revoked` の行の `source_ip`。
2. 更新の連鎖を読む:

   ```sql
   SELECT id, replaces_token_id, created_at, last_used_at, revoked_at, revoked_reason
   FROM forge.tokens WHERE device_id = <device_id> ORDER BY id;
   SELECT action, request_id, source_ip, created_at FROM forge.audit_log
   WHERE details->>'device_id' = '<device_id>' ORDER BY id;
   ```

3. 使われた場所が 1 台の PC で説明できるか（同じ `source_ip`、gstn の再試行）、別の場所か（別の `source_ip`）を見る。
4. 持ち主に、トークンのファイルを別の PC にコピーしたか、バックアップから戻したかを聞く。

## Mitigate

1. `revoke=failed` のときだけ: その PC を手で取り消す（設定の「接続している PC」、または承認済みの管理手順）。`[MUTATING — needs approval]`（ロールバック: 取り消しは戻せない。持ち主がつなぎ直す）
2. 説明がつかない場合: 持ち主の他のトークンとセッションも取り消す（runbook user-offboarding の手順）。`[MUTATING — needs approval]`
3. 持ち主に `gstn setup` でつなぎ直してもらう（持ち主の操作で、管理者の書き込みは不要）。

## Verify

- 手順 2 の SQL で、その PC の `revoked_at` が入り、トークンがすべて `device_revoked` であること。
- つなぎ直した新しい PC で、`FG-AUTH-0035` が出ないこと。

## Escalate

- 説明がつかない再利用が続く、または複数の持ち主で起きる: セキュリティ担当へ。インシデントとして記録する（`/incident`）。
- `revoke=failed` が繰り返す: 開発者へ（`revoke_error` のコードの runbook も見る）。
