# Runbook: agent-part-authoring（ブラウザで作った部品が公開できない。関連: FG-AGENT-0020、FG-AGENT-0021、FG-AGENT-0024）

計画 16 §11.2 P1（ADR-0032 Amendment 2026-12-07 P1）。マーケットプレイスの「部品を作る」は、`POST /api/v1/community-parts/{user}/{name}/author`
で部品（`part.toml` と Markdown 1 つ）を本人の private プロジェクト `<user>/agent-parts` に書き、コミットと注釈つきタグ `<name>/v<版>`
を 1 回の `update-ref` で置き、本人の push として記録し、コミュニティの部品として公開する。**公開の判定（静的な検査・段の許す一覧・
壊す指示）は git に書く前に全部終わる**ので、ここに来るのは用意か記録・公開の失敗だけ。

## Trigger

- `FG-AGENT-0020 PartAuthoringRepoUnavailable`（503、alert）: `<user>/agent-parts` を用意できない。git には何も書いていない。
  `reason`: `own_namespace_missing`・`name_taken`・`not_ready`（`state`）・`provision_failed`（`cause_code`）・`purging`。
- `FG-AGENT-0021 PartAuthoringPublishIncomplete`（503、alert）: コミットとタグは書いたが、記録（`record_failed`）か公開
  （`publish_failed`）で失敗した。タグは消していない。`cause_code` が元の失敗。`main_old`・`main_new` はこの要求が動かした
  `main`（やり直しの記録に入る。`main_old` が空なら作成）。
- `FG-AGENT-0024 PartAuthoringLimitReached`（409、info）: ひとりのコミュニティの版（取り消しも数える）が上限
  （`MAX_VERSIONS_PER_USER`、500）。`count`・`limit`。git には何も書いていない。
- 書く前の push と同じ検査（サーバー自身の `update-ref` には pre-receive フックが走らないため）: 秘密の規則
  `FG-GIT-0022`（`first_rule`・`first_path`）、blob の大きさ `FG-GIT-0021`。`main` で `<name>` がファイルなら
  `FG-GIT-0028 rule=part_dir_is_file`。どれも何も書いていない。

## Diagnose（読み取りのみ）

1. 利用者の問い合わせ番号でログを引く: `request_id` と `error_code`、`reason`、`cause_code`、`slug`、`tag`、`commit`、`project_id`。
2. 0020:
   - `SELECT r.id, r.state FROM forge.repositories r JOIN forge.projects p ON p.id = r.project_id WHERE p.id = <project_id>;`
   - `provision_failed` は `cause_code`（FG-GIT-*、FG-REPO-*）の runbook（`repo-storage`）を先に読む。`forge doctor` の storage の行。
   - `name_taken` は `<user>/agent-parts` に何があるか（削除待ちのプロジェクト、tombstone、本人が Maintainer でないプロジェクト）。
3. 0021:
   - 記録: `SELECT actor_user_id, details FROM forge.audit_log WHERE action = 'repository.pushed' AND project_id = <project_id> ORDER BY id DESC LIMIT 5;`
     タグの行（`"ref": "refs/tags/<name>/v<版>"`）があり `actor_user_id` が本人なら記録は済んでいる。
   - 公開: `gstn part view @<user>/<name>`（版が出ていなければ未公開）。`cause_code` が FG-AGENT-0014（署名鍵）なら runbook
     `agent-signing-key`、FG-DB-* ならデータベース。
   - git: `git --git-dir <repo> cat-file -p refs/tags/<name>/v<版>`（tagger が本人）、`rev-parse refs/heads/main`（タグのコミット）。

## Mitigate（変更は人の承認のあと）

1. 原因（`cause_code` の側: ストレージ、データベース、署名鍵）を直す。
2. 利用者に「同じ内容のまま、もう一度『公開』を押す」と伝える。0021 のやり直しは、タグが同じ部品の要約を指し、tagger が本人で、
   ほかの人の push の記録が無いときだけ、記録（無ければ）と公開だけをする（コミットもタグも作り直さない）。
3. 内容を変えてしまったときは FG-AGENT-0012（`tag_exists`）になる: 版を上げて公開してもらう。
4. 0020 `name_taken` は、利用者がその場所のプロジェクトを改名・削除するか、管理者が tombstone を解放してから公開し直す。

## Verify

- 応答が 201 で、`gstn part view @<user>/<name>` に版がある（段 `community`、持ち主が本人）。
- 0021 のやり直しなら応答の `resumed` が `true`、`main` のコミットは増えていない。

## 残る危険

- 0021 の状態のまま放っておくと、タグはあるが部品は公開されていない。害は無い（private のリポジトリ）が、版の番号は使えない。
- 記録や公開のあいだに利用者が内容を変えると、その版は使えなくなる（タグは消さない）。版を上げる。
