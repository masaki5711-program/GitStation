# Runbook: agent-supply-chain（FG-AGENT-0002、FG-AGENT-0016、FG-AGENT-0017、FG-AGENT-0026。関連: FG-AGENT-0003、FG-AGENT-0005、FG-AGENT-0006、FG-AGENT-0007、FG-AGENT-0013）

計画 16（ADR-0032）のエージェントの部品の署名か要約が合わないとき。リポジトリの `.claude/`・`CLAUDE.md`・`.mcp.json` は開発者の PC で
`node` として動くので、**改ざんの疑いとして扱う**（SEV2 から始め、影響の範囲が分かってから下げる）。

A1 の時点では、確かめるのは開発者の PC の `gstn agent verify` だけ（サーバーの公開・`forge/agent-lock`・取り消しは A5・A7 で足す。そのときこの
Runbook に手順を足す）。

## Trigger

- `gstn agent verify` が `FG-AGENT-0002` PartSignatureInvalid で終わった（終了コード 1）。`reason`:
  - `digest_mismatch`: lock の欄（ファイルの SHA-256 など）から作り直した要約が、lock の `digest` と違う。lock とファイルが一緒に書き換えられた。
  - `bad_signature`: 要約まで作り直されたか、署名・鍵が違う。
  - `signature_malformed`: 署名が base64 の 64 バイトでない。
  - `key_revoked`: 署名した鍵が失効している（鍵の盗難の対応の後に出る）。
- 開発者から「`gstn agent verify` が通らない」と問い合わせがあった。
- （A9）`FG-AGENT-0016` AgentUpdateNotOpened: 部品の版を取り消した後、そのプロジェクトの更新の MR を開けなかった（ジョブ
  `agent.update_merge_request` が `dead`）。`reason`: `no_author`（人が頼んだビルドが無い）、`author_not_allowed`（`denied_code`・`candidates`:
  ビルドを頼んだ人（新しい順に最大 5 人）がみな抜けた・無効になった・Developer でない・`agent-builder/*` が保護されている）、`closed_by_person`（同じ更新の MR を
  人が閉じた）。取り消した版がそのプロジェクトの lock に残り、`forge/agent-lock` は FG-AGENT-0006 で失敗し続ける。
- （A12）`forge doctor` の `agent.revoked_in_use` が `warn`: 既定の枝の先端の lock が取り消した版を使うプロジェクトの数と
  プロジェクト ID（名前・パスは出さない）。候補は取り消された版を選んだ終わったビルドのあるプロジェクトで、先端の lock で確かめる
  （手で書いた lock は候補に入らない — `forge/agent-lock` が FG-AGENT-0006 で失敗して見える）。

- （A5b）`FG-AGENT-0017` PartHookTestNotPassed: 公開が、サーバーが決めたフックの試験（部品のプロジェクトの `hook_test` のパイプライン、
  ジョブ `forge-hook-test`）の成功を待っている・試験が失敗した。`reason`: `started`（この公開が試験を積んだ）、`running`、`failed`
  （`status`・`job_error_code`。時間切れは FG-CI-0010）、`not_configured`（`agent.hook_test_image` が無い: 何も公開できない）。
  `failed` は**悪意か壊れたフックの疑い**として扱う（フックが 3 秒で終わらない・壊れた入力で 0 以外・ネットワークを待つ）。

- （P4）`FG-AGENT-0026` CommunityPartsDisabled: 管理者がコミュニティ（未審査）の部品をサーバー全体で禁止している。`reason`: `publish`
  （コミュニティの公開・ブラウザでの作成）、`build`（ビルダーの組み立て・preview・保存・適用に未審査の部品）、`base`（未審査のベース）、
  `lock`（`forge/agent-lock` が未審査の部品を固定する lock を失敗にした）。**故障ではなく方針**。`forge doctor` の `agent.community_policy`
  が今の状態・最後に変えた人（利用者 ID）と時刻・公開中の未審査の版の数を出す。

## Impact

- その作業ツリーで Claude Code を動かすと、公開されていないフックや規則が動く恐れがある。同じ版の lock を持つ全リポジトリ・全開発者が対象になりうる。
- 1 人の作業ツリーだけなら SEV3。`main` にある lock・ファイルで起きるなら SEV2（全員の PC）。

## Diagnose（読み取りのみ）

1. 開発者に出力を JSON でもらう: `gstn agent verify --json`。`problems[].subject` に `slug@version key <kid>`、`reason` がある。
2. どこが変わったか（開発者の作業ツリーで、読むだけ）:
   - `git status -- .claude CLAUDE.md .mcp.json .gitstation` — まだコミットしていない変更か。
   - `git log -p -- .gitstation/agent.lock.json .claude` — 誰が、どのコミット・MR で lock とファイルを変えたか。ビルダーの MR（A7 以降はボットの
     コミット）以外の変更が疑わしい。
   - `main` で起きるか: 新しい clone か `git worktree add` した `main` で `gstn agent verify`。
3. `key_revoked` なら、鍵の失効の記録（A3 以降は `forge.agent_signing_keys.revoked_at`）と失効の理由を管理者に確かめる。
4. 同じ `slug@version` を使う他のリポジトリ（A5 以降は `gstn part view <slug>` の利用先）。
5. （A9）取り消しの後の更新の MR（読み取りのプール）:
   `SELECT id, state, attempts, last_error_code, payload FROM forge.jobs WHERE kind = 'agent.update_merge_request' ORDER BY id DESC`
   — 取り消しのトランザクションが、その版を選んだビルドのあるプロジェクトごとに 1 つ入れる（dedup `agent_update_revoked:<version_id>:<project_id>`）。
   `succeeded` のジョブはログの `forge.agent.update_opened`（`iid`）か `forge.agent.update_skipped`（`reason`: `not_in_lock` = もう誰かが更新した、
   `up_to_date`、`no_lock`）を持つ。`dead` は `last_error_code`（FG-AGENT-0016 なら `reason`）を見る。
6. （A12）まだ使っているプロジェクトの数: `forge doctor` の `agent.revoked_in_use`（読むだけ、30 秒まで、候補は 200 件まで）。
   `could not be read`・`cut at`・`stopped after` が付くときは数えきれていない（`repositories.storage` も見る）。

7. （A5b）フックの試験（読み取りのプール）:
   `SELECT t.slug, t.sha, t.requested_by, p.id, p.status, j.status, j.error_code, j.runner_id FROM forge.agent_hook_tests t
   JOIN forge.ci_pipelines p ON p.id = t.pipeline_id JOIN forge.ci_jobs j ON j.pipeline_id = p.id WHERE t.slug = '<slug>' ORDER BY t.id DESC`。
   ジョブのログ（`gstn ci view <pipeline_id> --project <部品のプロジェクト>`）に、フックごと・場合ごとの `ok` / `FAIL <hook> [<case>]: …` と
   最後の行 `forge hook test: N hook script(s), M failure(s)` がある。`pending` のままなら Runner が取っていない（FG-CI-0005、Runbook `ci-runner`）。
   `FG-CI-0008 hook_test_claim_invalid` / `hash_mismatch` は Runner と forge の版の違い（同じ `forge_agent::hook_test` から作る定義の hash が合わない）か、
   壊れた claim。`node is not in the image`（終了コード 3）はイメージの誤り。

8. （計画 16 B4）コミュニティの部品（`@<user>/<name>`、持ち主がひとりで出した、レビューなし）か（読み取りのプール）:
   `SELECT slug, tier, owner_user_id FROM forge.agent_parts WHERE slug = '<slug>'`。版の `ci_pipeline_id` は NULL で、署名は
   `tier=community` の文（公式として出すと `bad_signature`）。中身は Markdown だけ（FG-AGENT-0018 が公開・生成・`verify_lock` で断る）。
   公開の記録は `forge.audit_log` の `agent_part.version_published`（`details.tier`・`owner_user_id`・`tag_pusher`）。疑わしい版は持ち主か管理者が
   `POST /api/v1/community-parts/{user}/{name}/versions/{version}/revoke` で取り消す（人の承認のあと、Mitigate と同じ）。
   （2026-12-07）壊す指示（`rm -rf /`・main への force push・`--no-verify`・`DROP TABLE`・`curl … | sh`・権限の確認を外す指示・`~/.ssh` や
   `.env` を読む指示・`sudo` など）も FG-AGENT-0018 `community_destructive_instruction` で自動で断る。`subject` は `<規則> <パス>:<行>`。
   `subject` の末尾の `rules=v<N>` は判定に使った規則表の版（`RULES_VERSION`）。公開済みの版を同じ検査に通すには、版のファイルを取り出して `gstn part check <dir> --community`（手元・オフライン、読むだけ）。
   規則は `forge-agent/src/destructive.rs` の 1 つの表。行で照らすだけなので、言い換えた指示はすり抜け得る: 疑わしければ中身を人が読む。
   `gstn part publish --community <name> --project <path> --version <v>` は読む API でプロジェクトとタグを確かめ、入力済みのフォームの
   アドレスを出すだけ（公開のルートは呼ばない。公開は人が画面で押す）。アドレスには確かめたコミット（`commit=`）が入り、画面はそのコミットと
   ファイルの一覧をボタンの前に出し、`expected_commit` として送る。その後にタグが動いていれば FG-AGENT-0019 `tag_moved` で断る
   （動かした人は `forge.audit_log` の `repository.pushed` で分かる。読むだけ）。

## Mitigate（変更は人の承認のあと）

1. **その作業ツリーで Claude Code を動かさない**ように開発者に伝える（既に動かしたなら、その PC を調べる対象にする）。
2. 作業ツリーを最後に確かめた状態へ戻す: `git restore --source <確かめたコミット> -- .claude CLAUDE.md .mcp.json .gitstation` の後、
   `gstn agent verify` が通ることを確かめる。`main` に入っているなら、戻す MR を作り、人の Maintainer が承認する（自動マージにしない。ADR-0017 Amendment
   2026-11-12 の `agent_config`）。
3. 変えた人とその MR を記録する。意図した変更（手で足した規則など）なら、ビルダーの MR で `custom` として入れ直す。
4. `key_revoked` なら、部品を新しい鍵で公開し直し、使っているリポジトリを更新の MR で直す（A5・A9。鍵は Runbook `agent-signing-key`）。
5. **疑いの版を取り消す**（画面 `/-/marketplace/<slug>`、公開のグループの Maintainer か管理者、人だけ。取り消しは最終）。A9 以降、取り消しは
   その版を使う各プロジェクトに更新の MR を 1 回だけ開く（ビルドを頼んだ人のうち新しい順に最初に許される人の名前で、`agent-builder/<lock の要約>` の枝。自動マージは
   しない: 作成者ではない Maintainer の承認が要る）。置き換えの stable の版が無ければ、その部品は MR で外れる。
6. （A9）`FG-AGENT-0016` のプロジェクトは、そのプロジェクトの Developer 以上の人に **更新を頼んでもらう**
   （`POST /api/v1/projects/{id}/agent-builder/update`。その人の名前で開く）。`closed_by_person` は閉じた理由を確かめ、それでも更新が要るなら
   枝 `agent-builder/<digest>` を消してから頼む。開発者には、マージまで `gstn agent verify` が通らない作業ツリーで Claude Code を動かさないよう伝える。

7. （A5b）`FG-AGENT-0017`:
   - `started` / `running`: 待って、もう一度公開する（試験は部品とコミットごとに 1 回だけ積まれる）。
   - `failed`: ログの `FAIL` の行を作者と確かめる。部品の誤りなら直して MR → マージ → 新しいコミットに tag → 公開。失敗した試験は
     そのコミット・そのイメージで最終で、**再実行できない**（`gstn ci retry` は FG-CI-0003 `hook_test_not_retried`: ゆらぐフックを通さない）。
     Runner の都合（イメージを取れなかった、FG-CI-0004 で尽きた）でも新しいコミットにする。意図が疑わしいフックなら公開しない・既に公開した版は
     5 で取り消す。
   - `not_configured`: 運用者が `node` の入ったイメージを社内レジストリに置き、ダイジェストで `agent.hook_test_image = "<registry>/<name>@sha256:<64 hex>"`
     （または `FORGE_AGENT_HOOK_TEST_IMAGE`）を設定して forge を再起動する。Runner の `image_registries` にそのレジストリが要る。
     イメージを替えると、まだ公開していない版は新しいイメージで試験し直す（前の合格は数えない）。

8. （P4）`FG-AGENT-0026`: 禁止が意図どおりなら、未審査の部品を公式の部品に入れ替える（ビルダーで枠を入れ替えて適用の MR）。禁止を解くのは管理者の
   web セッションだけ（アカウントの設定 → 管理 → 「コミュニティ（未審査）の部品」→ 許可する。確認の画面が影響を出す。監査
   `agent_community_policy.changed`）。エージェント・PAT・ボット・サービスアカウントでは変えられない（403）。`reason=lock` の枝は、
   入れ替えた lock を push するか、禁止を解いた後にもう一度 push して `forge/agent-lock` を確かめ直す（方針を変えても、確かめ直すまで既存の
   チェックの表示は変わらないが、禁止中はマージの依頼・マージのジョブ・マージキューが先頭の lock を読み直して FG-AGENT-0026 `reason=lock`
   で断る — `detail`: `community_part`（`parts`）・`lock_unreadable` など）。方針の履歴（読み取りのプール）:
   `SELECT id, forbidden, changed_by, created_at FROM forge.agent_community_policy_changes ORDER BY id DESC LIMIT 20`（追記だけ。行は消せない）。

## 公式のベースを公開する（計画 16 §11.5 P4 B7。人の作業）

公式のベース `claude-code-v2-standard`・`claude-code-tmux-standard` の元は product リポジトリの
`ops/agent-parts/bases/<slug>/part.toml`（`kind = "base"`、ファイルなし、アダプター・既定の部品の範囲・入れ替えられる枠）。形は
`forge-agent` のテスト `official_bases_tests`（parse・lint・中の部品からの compile・枠の入れ替え）が確かめる。**公開は人が 2 人で行う**:
タグを付けた・push した・コミットした人は公開できない（FG-AGENT-0009）。**エージェント（Claude を含む）は公開も承認もしない**。

ベースは中の部品を参照するだけなので、**中の部品を先に公開する**（無い部品を指すベースはビルダーで FG-AGENT-0008 `SelectionUnresolved`。
半端なモデルは作らない）。中の部品の slug（`gstn part import` の `<kind>-<id>` の規則）:

| 部品 | 種類 | 元 | 使うベース |
|---|---|---|---|
| `adapter-claude-code-v2` | adapter | W1 `marketplace/`（`gstn part import --format marketplace` がアダプターを作る） | v2 |
| `adapter-claude-code-tmux` | adapter | 同上 | tmux |
| `agent-planner`・`agent-code-reviewer`・`agent-tdd-guide` | agent | 元のリポジトリの `.claude/agents/`（`--format claude`） | 両方 |
| `agent-team-lead` | agent | TMUX 版の `.claude/agents/` | tmux |
| `command-team` | command | TMUX 版の `.claude/commands/` | tmux |
| `skill-tdd-workflow` | skill | `.claude/skills/` | 両方 |
| `rule-git-workflow` | rule | `.claude/rules/` | 両方 |
| `command-kanflow`・`hook-kanflow-claim`・`mcp-kanflow` | command・hook・mcp | W1 `marketplace/` | 両方 |

元のリポジトリで名前が違うときは、部品の slug を変えずに `part.toml` の `parts` を直す MR を作る（公開した slug は不変）。

1. **中の部品を作る（作者、自分の PC）**: 元のリポジトリで `gstn part import --format marketplace --out <空のディレクトリ>`（と
   `--format claude`）。`--declare-from-scan` は要る能力だけ（フックは `exec`、MCP は `network`。`permissions` は作者が自分で書く）。
   `import-report.json` の `inferred_from` を MR に貼る。
2. **部品のリポジトリへ MR（作者）**: 公開のグループの部品のプロジェクトに `<slug>/` を足す MR。CI（フックの部品は `forge-hook-test`、
   FG-AGENT-0017）を緑にし、**作者ではない Maintainer** が中身を読んで承認・マージする（`agent_config` の止めにより自動マージはしない）。
3. **タグ（作者）**: マージしたコミットに `<slug>/<version>`（例 `agent-planner/1.0.0`）の注釈つきタグを付けて push。
4. **公開（作者・tag を付けた人・push した人以外の Maintainer か管理者。web セッション）**: `/-/marketplace/<slug>` の「公開」で
   タグを選ぶ（`gstn part publish` は開く画面を出すだけ）。CI が緑でない・`main` に無いコミットは FG-AGENT-0004、自分のタグは FG-AGENT-0009。
   中の部品すべてで繰り返す（アダプターを最初に）。
5. **ベースの MR とタグ（作者）**: `ops/agent-parts/bases/<slug>/` を部品のリポジトリの `<slug>/` に写して MR（ファイルは `part.toml` だけ。
   中身の無いベースはフックの試験なしで公開できる — 計画 16 §11.6 の 6）。別の Maintainer が承認・マージし、作者が
   `claude-code-v2-standard/1.0.0`・`claude-code-tmux-standard/1.0.0` をタグにして push。
6. **ベースの公開（2 人目）**: 4 と同じく作者以外が `/-/marketplace/claude-code-v2-standard`・`…/claude-code-tmux-standard` で公開。
   公開の段は公式（`tier=official`）。
7. **確かめる**: `/-/marketplace/-/builder?base=claude-code-v2-standard@1.0.0` で「確かめる」が既定の枠で通り、結果がすべて「公式」で
   「自動ではマージされない」の行が無いこと。tmux も同じ。`agent_part.version_published` の監査の行がベースと中の部品の分だけある。

版を上げるとき（中の部品の範囲を変える・枠を足す）は、`ops/agent-parts/bases/` を直してテストを通し、上の 5〜7 を新しい版で行う。

## Verify

- 開発者の作業ツリーと `main` の両方で `gstn agent verify` が終了コード 0、`problems: []`。
- 原因の変更（コミット・MR）が特定され、インシデントの記録に書かれている。
- （A9）取り消した版を使っていた各プロジェクトで、更新の MR がマージされ、`forge/agent-lock` が `main` で緑。`agent.update_merge_request` の
  `dead` のジョブが残っていない（残るものは 6 の手で頼んだ更新で置き換わっている）。
- （A12）`forge doctor` の `agent.revoked_in_use` が `ok`。
- （A5b）試験のパイプラインが `succeeded` で、公開が通った（`agent_part.version_published` の監査の行）。
- （P4）`forge doctor` の `agent.community_policy` が意図した状態（`allowed` / `FORBIDDEN`）。禁止中は、未審査の部品を含む lock の枝の
  `forge/agent-lock` が失敗し、MR の画面に「未審査の部品を含む — 自動マージされません」の帯と禁止の行が出る。

## 関連

- ADR-0032（形・要約・署名）、計画 16 §8（危険と対策）、Runbook `agent-signing-key`。
- FG-AGENT-0007（ファイルだけが lock と違う: 手で編集）、FG-AGENT-0005（宣言していない能力）。
