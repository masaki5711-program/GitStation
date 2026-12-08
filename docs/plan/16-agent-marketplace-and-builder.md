# 16 エージェントのマーケットプレイスとエージェントビルダー（W15）

- 作成: 2026-11-11（`planner`。コードは `main` dbc3a30 で確かめた）
- 状態: 案。§9 の 2〜7 は推奨で決定（2026-11-11、利用者の「推奨で進めて」）。§9 の 1 は決定（2026-11-12、利用者が推奨を承認）。

## 0. 目標（1 文）

プロジェクトのリポジトリに、マーケットプレイスで選んだ部品（スキル・エージェント・規則・フック・コマンド・MCP）から Claude Code の環境（`.claude/`・`CLAUDE.md`・`.mcp.json`）を MR で作り、どの部品のどの版かを `.gitstation/agent.lock.json` で固定し、署名で中身が変わっていないことを確かめられるようにする。

**最大の注意**: フックは開発者の PC で `node` として動く。悪意のある部品が 1 つ入ると、それを使う全員の PC でコードが動く。だからこの計画は、マーケットプレイスを作ることより先に「署名がなく検査を通っていない `.claude/` が `main` に入らないこと」を作る。

## 1. 前提の点検

### 1.1 決まっていること（議論し直さない）

| 決定 | 出典 |
|---|---|
| 1 プロジェクト = 1 リポジトリ。ビルダーが `.claude/`・`CLAUDE.md`・`.mcp.json` を作る | 09 §3 |
| 生成は MR で入れる（直接コミットしない） | 09 §4 |
| 部品に版と署名。`.gitstation/agent.lock.json` で版を固定 | 09 §4 |
| フックは CI でテストしてから公開。公開の権限は権限の表に行を足す | 09 §4 |
| API は `agent-builder/recommend`・`agent-builder/compile`・`rules/inject-lesson` | 09 §7 |
| フックは Node.js（CommonJS、標準モジュールだけ）、フェイルオープン、3 秒で打ち切り、止めるのは `exit 2` だけ | 09 §3.1・§9 |
| IR とアダプターを分ける（`target-adapter.yaml`）。`enabled: false` の部品は次の生成で消す。Dry-Run と世代の移行 | 09 §4 |
| ベースモデルは `claude-code-v2` と `claude-code-tmux` | 09 §3.2 |
| 教訓の注入は確認済みだけ、MR で入れる | 09 §6・§9 |
| 推薦はローカル LLM が提案し、決めるのは人 | 09 §4 |

### 1.2 コードで確かめたこと

| 項目 | 状態 | 根拠 |
|---|---|---|
| マーケットプレイスとビルダーのコード | 無い | `crates/` |
| エラーの領域 `AGENT` | 無い | `crates/forge-errors/build.rs:39-41` |
| **危険の規則が `.claude/`・`CLAUDE.md`・`.mcp.json`・`.gitstation/` を見ていない** | C9（自動マージ、既定 `full`）が入ると、フックを書き換える MR が人の目を通らずに `main` に入りうる | `crates/forge-core/src/risk.rs:391-405,539-577` |
| 鍵ファイルの読み方（kid、所有者だけ、入れ替え） | ある。署名の鍵に使える | ADR-0013 Amendment |
| ADR の番号 | W15 は **0032**（0030・0031 は M4 が予約） | `docs/adr/`、14 §5 |
| 最初の部品の元 | root のエージェントモデルと、TMUX 版・Ver2 の `refactor/Lcross-NOPBI-marketplace-parts`（Kanflow 連携の 8 部品、未統合。中身は着手前に確かめる） | handoff 2026-10-30 §7 |

### 1.3 前提への意見

- **forge 自身（root と `Git/`）はビルダーの対象にしない**（2 つのリポジトリの構成）。root からは部品を切り出すだけ。
- **ビルダー専用の作業場所は作らない**。部品の作成・修正・確認は普通のリポジトリと MR で行い、公開の時に DB に固める。
- **推薦は M5 を待たない**。最初は決まった規則（`project_type`、仕様書の frontmatter のタグ）。LLM は M5 で足す。
- 同僚のフィーチャーブランチをチェックアウトすると、そこのフックが動く（git の性質）。サーバーでは防ぎきれないので §8 の残る危険に書き、`main` を守ることに集中する。
- 着手前に確かめる: サーバー側でコミットを作る仕組み（ADR-0017 / 0027）、C2 のパイプラインにサーバーが決めたジョブを足せるか、TMUX 版・Ver2 の部品の形、Kanflow W11 の「確認済み」の状態。

## 2. 決めたこと（推奨）

### 2.1 部品の形と置き場所 — 案 C

| 案 | 中身 | 判断 |
|---|---|---|
| A | git リポジトリだけ。生成のたびに tag を読む | tag を動かされると中身が変わる。権限の判定が増える |
| B | DB の行と blob（アップロード） | MR の確認の外で作られる。C6 待ち |
| **C（採用）** | **作るのは git、公開で DB に固める。** `marketplace/parts` リポジトリに `<slug>/v1.2.3` の tag。公開でサーバーがその SHA の木を git（argv・`--`・時間切れ）で読み、検査し、決まった並びで要約し、署名し、DB に入れる（追記だけ、1 版 1 MiB まで） | 確認は普通の MR。公開後は不変。生成は DB だけを読む純粋な処理 |

部品の形: ディレクトリ 1 つに `part.toml`（`slug`、`kind` = skill / agent / rule / hook / command / mcp / adapter、`version`（semver）、`requires`、`capabilities`、`files`）と中身。W1 の形（`SKILL.md` の階層と frontmatter）をそのまま入れられる。

### 2.2 署名 — 案 S2

**サーバーの Ed25519 の鍵で、決まった並びの要約に署名する。** 署名は人が公開を承認し、CI が緑になった後だけ。鍵ファイルは ADR-0013 の形（`agent.signing_keys_file`、kid、入れ替え）。公開鍵は `GET /api/v1/agent-keys` で配り、`gstn` は手元にも保持する。誰が出したかは監査とイベントに残す。人ごとの SSH 署名（S1）と両方（S3）は M8 の拡張。

**確かめる場所は 3 つ**: 生成のとき（サーバー）、必須のチェック `forge/agent-lock`（`main` に入る前）、`gstn agent verify`（PC。リポジトリの中のフックに確かめさせない）。

### 2.3 クレート（契約 9 を変える → root の MR W15-0 が先）

- 純粋なクレート **`forge-agent`**: `part.toml` と lock の解析、lint、要約、Ed25519 の確かめ、フックの静的な検査、アダプターによる生成。I/O なし。`gstn` から使う。
- 機能のクレート **`forge-marketplace`**: DB、git、MR の作成、署名（鍵ファイル）。

## 3. データ（すべて追記のマイグレーション。`tables.toml` と doctor も直す）

| 表 | 主な列 | 規則 |
|---|---|---|
| `agent_parts` | `slug`（一意）、`kind`、`source_project_id`、`deprecated_at` | slug は公開のグループの中だけで作れる |
| `agent_part_versions` | `part_id`、`version`、`channel`（beta / stable）、`source_sha`、`tag`、`manifest`、`digest`、`signature`、`key_id`、`capabilities`、`published_by`、`ci_pipeline_id`、`state`、`revoked_reason` | (part, version) は一意で上書きしない。変えてよいのは `state`・`channel` だけ（監査に残す） |
| `agent_part_files` | `version_id`、`path`、`mode`、`sha256`、`content` | 追記だけ（ADR-0018）。1 版 1 MiB、200 ファイルまで |
| `agent_signing_keys` | `kid`、`public_key`、`created_at`、`retired_at`、`revoked_at` | 秘密の鍵は DB に入れない |
| `agent_builds` | `project_id`、`requested_by`、`adapter_version_id`、`selection`、`lock_digest`、`dry_run`、`mr_id`、`state`、`error_code`、`request_id` | 生成と更新の記録 |
| `agent_lesson_injections` | `project_id`、`kanflow_lesson_id`、`idempotency_key`（一意）、`text_digest`、`confirmed_by`、`mr_id`、`state` | 二重の MR を防ぐ |

lock には 09 §4 の項目に、部品ごとの `digest`・`key_id`、生成したファイルごとの `sha256`、`custom`（手で足したファイル。人の承認が要る）を足す。

## 4. 操作と権限の表（allow と deny の両方）

| Action × Resource | allow | deny |
|---|---|---|
| AgentPartRead / List | サインインした人、ボット、エージェント | 匿名 → 401 |
| AgentPartPublish | `marketplace` グループの Maintainer 以上、**人の Web セッションだけ**、tag の作者とは別の人 | Developer → 403、トークン・エージェント・サービスアカウント・代理 → 403、作者本人 → `FG-AGENT-0009`。`network` の能力の部品は管理者だけ |
| AgentPartPromote（beta → stable） | 同上 | 同上 |
| AgentPartRevoke | 公開グループの Maintainer 以上か管理者、人だけ | エージェント、トークン |
| AgentKeyRead | サインインした人、ボット | 匿名 |
| AgentBuilderRecommend | `RepoRead` と同じ。エージェントは仕様書に機密の印が無いときだけ | 見えない → 404 |
| AgentBuilderCompile（`dry_run`） | Developer 以上、エージェントも可 | Reporter → 403 |
| AgentBuilderCompile（MR を作る） | Developer 以上、**人だけ** | **エージェント → 403**（自分の守りを書き換えない）、サービスアカウント → 403 |
| RuleInjectLesson | Kanflow の代理（ADR-0025）、本人が Developer 以上、教訓が確認済み | 未確認 → `FG-AGENT-0010`、代理でない → 403 |
| 署名の鍵の管理 | HTTP に出さない。`forge admin agent-key` だけ | — |

## 5. エラーコード（仮。領域 `AGENT`）

| 番号・名前 | 内容 | 重さ |
|---|---|---|
| 0001 PartManifestInvalid | `part.toml` の形、許していない置き場所、symlink、大きさ | info |
| 0002 PartSignatureInvalid | 署名・要約が合わない（改ざんの疑い） | **alert**（runbook `agent-supply-chain`） |
| 0003 SigningKeyUnavailable | 鍵ファイルが無い・読めない・DB と合わない | **alert**（`agent-signing-key`） |
| 0004 PartChecksNotGreen | パイプラインかフックのテストが緑でない | info |
| 0005 PartCapabilityUndeclared | 宣言していない `require` や能力 | info |
| 0006 PartVersionRevoked | lock が取り消された版を指す | warn |
| 0007 AgentLockMismatch | 管理しているファイルが lock と違う、未承認の `custom` | warn |
| 0008 SelectionUnresolved | 版の範囲に合わない、部品どうしがぶつかる | info |
| 0009 PublishSelfApproval | tag の作者が自分で公開 | info |
| 0010 LessonNotConfirmed | 未確認の教訓の注入 | info |
| 0011 RecommendDegraded | LLM に届かず規則だけで推薦（`source=rules` と出す） | warn |
| 0012 PartVersionExists | 同じ版の再公開 | info |
| 0013 McpEndpointNotAllowed | `.mcp.json` の行き先が社内の許可の一覧に無い（契約 8） | info |

## 6. API・gstn・画面

- API: `GET /api/v1/agent-parts`（`kind`・`channel`・`q`）、`…/{slug}`、`…/{slug}/versions/{v}`、`POST …/{slug}/versions` `{tag}`、`…/{v}/promote`、`…/{v}/revoke`、`GET /api/v1/agent-keys`、`POST /api/v1/repos/{id}/agent-builder/recommend`、`…/compile` `{selection, dry_run}`、`GET …/agent-builder`、`POST /api/v1/repos/{id}/rules/inject-lesson`。
- `gstn part list|view|publish|promote|revoke`、`gstn agent recommend|preview|apply|status`、**`gstn agent verify`**（手元で lock・要約・署名・取り消しを確かめる。ネットに届かないときは手元の鍵で確かめ、そう出力する）。
- 画面（ja / en / id）: `/-/marketplace`（種類のタブ、beta / stable、**能力の印**「コマンドを実行する」「ネットワークを使う」「権限の設定を広げる」）、部品の詳細、プロジェクトの設定 →「エージェント」（アダプター、推薦のチェックボックス、Dry-Run の差分、「MR を作る」、更新の帯）、公開のダイアログ（CI の結果と能力の差分）。

## 7. MR の分け方と順序

各 MR の終わり: fmt・clippy・nextest、`gen-catalog` / `gen-authz` の差分なし、`/review` で CRITICAL / HIGH なし（評価役は 2 つまで）。

| # | ブランチ | 中身 | 先に書くテスト（例） | 評価役 | 着手 |
|---|---|---|---|---|---|
| W15-0 [root] | `chore/harness-w15-agent-supply-chain` | 契約 9 に `forge-agent`・`forge-marketplace`、誤りの契約に `AGENT`、`security-reviewer` に供給網の観点と eval | eval `undeclared-child-process-hook`、`agent-config-auto-merge` | `harness-optimizer` | 今すぐ |
| A1 | `feat/core-agent-part-format` | `forge-agent`: 解析・lint・要約・Ed25519・静的な検査・`gstn agent verify`。ADR-0032 | `manifest_rejects_path_outside_claude_dir`、`digest_is_independent_of_file_order`、`verify_rejects_one_byte_change`、`scan_flags_undeclared_child_process`、`mcp_external_host_rejected` | `rust-reviewer`、`security-reviewer` | 今すぐ |
| **A2★** | `feat/core-risk-agent-config` | `risk.rs` に `agent_config` の規則（`.claude/**`・`CLAUDE.md`・`.mcp.json`・`.gitstation/**`）。重さは §9 の 1 | `claude_hook_change_is_flagged`、`mcp_json_change_is_flagged`、`unrelated_json_not_flagged` | `security-reviewer`、`pr-test-analyzer` | **今すぐ。C9 より前** |
| A3 | `feat/db-agent-marketplace` | §3 の表、追記だけのトリガー、`agent.signing_keys_file`、doctor | `part_files_update_refused`、`key_file_insecure_permissions_refused` | `database-reviewer`、`security-reviewer` | A1 の後 |
| A4 | `feat/auth-agent-marketplace` | §4 の Action と権限の表 | `publish_denied_for_agent_token`、`publish_denied_for_tag_author`、`compile_mr_denied_for_agent` | `authz-matrix-auditor`、`security-reviewer` | C11 の後（`authorize.rs` の衝突を避ける） |
| A5 | `feat/marketplace-publish` | 公開（tag → SHA → 検査 → 署名）、**サーバーが決めたフックのテストのジョブ**（ダイジェスト固定、ネットワークなし）、取り消し、beta → stable、`gstn part` | `publish_refused_when_pipeline_not_green`、`moved_tag_after_publish_has_no_effect` | `ci-runner-security-reviewer`、`git-protocol-reviewer` | A3・A4 の後 |
| A5b | `feat/ci-marketplace-hook-test` | A5 から分けた**サーバーが決めたフックのテストのジョブ**（`forge_agent::hook_test`、`agent.hook_test_image` のダイジェスト固定、ネットワークなし、作業ツリーは読み取り専用、5 分）。公開はその部品・そのコミットの試験の成功を求める（FG-AGENT-0017）。**済み（2026-11-30、ADR-0032 Amendment A5b）** | `publish_refused_without_hook_test`、`hook_test_job_has_no_network`、`author_cannot_override_hook_job`、`publish_succeeds_after_hook_test_pass` | `ci-runner-security-reviewer`、`security-reviewer`、`database-reviewer` | A5 の後 |
| A6 | `feat/marketplace-seed-parts` | `marketplace/parts` を作り、root と TMUX 版・Ver2 の部品を移す。アダプター 2 つ | 全部品で `gstn agent verify` が通る | `security-reviewer` | A5 の後 |
| A7 | `feat/marketplace-compile` | 生成、Dry-Run、ボットのコミットで MR、規則だけの推薦、必須のチェック `forge/agent-lock` | `compile_is_deterministic`、`lock_check_fails_on_hand_edited_hook`、`builder_mr_not_auto_merged` | `security-reviewer`、`rust-reviewer` | C9 の後 |
| A8 | `feat/ui-marketplace-builder` | §6 の画面 | 能力の印の読み上げ、権限の無い人にボタンを出さない | `a11y-architect`、`design-reviewer` | A7 の後 |
| A9 | `feat/marketplace-updates` | 更新と世代の移行の MR、取り消しで更新 MR、通知 | `revoke_opens_update_mr_once` | `database-reviewer`、`silent-failure-hunter` | A7 の後 |
| A10 | `feat/integ-inject-lesson` | 教訓の注入（規則のファイルに追記する MR だけ） | `unconfirmed_lesson_refused`、`lesson_text_cannot_touch_settings_json` | `security-reviewer`、`authz-matrix-auditor` | C9 と Kanflow W11 の後 |
| A11 | `feat/llm-agent-recommend` | 仕様書を M5 のゲートウェイで読み、推薦に理由 | `llm_down_returns_rules_with_degraded_flag`、`confidential_spec_not_sent_to_llm` | `security-reviewer` | M5 の後 |

## 8. 運用と危険

- runbook: `agent-supply-chain`（疑いの版の取り消し → 使っているプロジェクト → 更新の MR → 開発者への `gstn agent verify` の依頼文 → 鍵の失効の判断。変更は人の承認）、`agent-signing-key`、`agent-lock`、`agent-marketplace`。
- doctor: `agent.signing_keys`、`agent.revoked_in_use`、ファイルの要約の抜き取りの確かめ。メトリクス: `agent_signature_failures_total`（警報）、`agent_lock_check{result}`、`agent_publish_total`。

| 危険（すべて CRITICAL として扱う） | 対策 |
|---|---|
| 悪意のある部品の公開（内部の人） | 二人の目、能力の宣言と静的な検査、サーバーが決めたフックのテスト、beta で 3 日、取り消しと自動の更新 MR |
| 公開後の DB や tag の書き換え | 3 か所での確かめ、追記だけ、tag を動かしても公開済みは不変 |
| マーケットプレイスを通さず `.claude/hooks` を手で書き換える MR | A2 の危険の規則、`forge/agent-lock`、自動マージから外す |
| `settings.json` の permissions を広げる | 能力 `permissions` の宣言、Dry-Run で赤く出す |
| 規則や CLAUDE.md の文へのプロンプトの注入 | 文の部品も二人の目。教訓は規則のファイルにだけ |
| `.mcp.json` が社外を向く・秘密を含む | 0013 の許可の一覧、公開時の秘密の検査 |
| 署名の鍵の盗難 | 鍵ファイルの権限、kid の失効、`gstn` の手元の鍵の更新 |
| **残る危険**: 同僚のブランチをチェックアウトするとフックが動く | ワークスペースの信頼の確認、チェックアウト後の `gstn agent verify` の案内、MR の画面でフックの変更を目立たせる |
| 部品の更新で全員のモデルが一度に壊れる | beta / stable、前の版に戻す MR を 1 クリックで |

## 9. 利用者に聞くこと

1. **決定（2026-11-12、利用者が推奨を承認）**: `forge/risk` の `stop` の規則 `agent_config`（A2）。`forge/agent-lock` が緑なら外す例外は A7 で足す（それまで例外なし）。ADR-0017 Amendment（2026-11-12）。
   元の問い — 手で `.claude/` を変える MR を自動マージで止めるか: 今の「止めるのは 3 つだけ」（プログラムの破壊・DB の破壊・個人情報の流出）に、**4 つ目「開発者の PC で動くコードの変更」を足す**ことを推奨。対象は `forge/agent-lock` が緑でない `.claude/**`・`.mcp.json` の変更。ビルダーの MR も Maintainer の人の承認を 1 つ要る。ほかの自動マージは今のまま。A2 が C9 より前に要る。
2. 公開できる人: `marketplace` グループの Maintainer 以上で、作者とは別の人。**決定（推奨）**。
3. 署名の鍵: サーバーの Ed25519 の鍵 1 本と予備の kid。オフラインの root 鍵は M8。**決定（推奨）**。
4. 部品のリポジトリ: `marketplace/parts` の 1 つに部品ごとの tag。**決定（推奨）**。
5. 社外の部品: 入れない（オンプレの契約）。**決定（推奨）**。
6. forge 自身はビルダーの対象にしない。root からは部品を切り出すだけ。**決定（推奨）**。
7. 教訓からのフック: 自動の注入は規則のファイルだけ。止めるフックは人が部品として公開する道を通す。**決定（推奨）**。

## 10. 改訂（2026-12-04）— マーケットプレイス上のビルダー、ベース、マイモデル、利用者による公開

利用者の依頼（2026-12-04）: ビルダーをマーケットプレイス上に置き、「大枠のベース」から細かい部品を揃えてエージェントモデルを組み立て、
ダウンロードできるようにし、自分のエージェントモデルとして保存でき、部品は利用者が自由に公開できるようにする。

### 10.1 決定（利用者、2026-12-04、どれも推奨どおり）

1. **公開は 2 段**: **コミュニティ（未審査）** は部品の持ち主が一人で公開できる。対象は文と参照だけの部品（skill / agent / rule /
   command / ベース）。フック、`exec`・`network`・`permissions` の能力を宣言する部品、静的検査で引っかかった部品は **公式**
   だけ（今の二人承認、FG-AGENT-0009）。段は署名の対象に入れ、後から書き換えられない。
2. **ビルダーの本体はマーケットプレイス**（`/-/marketplace/builder`）: ベースを選ぶ → 枠ごとに部品を入れ替える → 差分と能力の印 →
   保存 / ZIP / プロジェクトへの適用（MR）。プロジェクト設定の「エージェント」は、マイモデルから適用・更新する画面とビルダーへの
   リンクにする。
3. **マイモデルは既定で本人だけ**: 人に渡すときは「ベースとして公開」（コミュニティの段）を通す。グループ内の共有は後回し。
4. **未審査の部品はリポジトリに入れてよいが、自動マージしない**: MR と lock に「未審査」と表示し、`forge/agent-lock` が緑でも自動
   マージの例外を当てない（人が承認する）。管理者は設定で全体を禁止できる。

### 10.2 形

- **ベース** = 部品の種類 `kind = base`。アダプター 1 つ、既定の部品の組（版の範囲つき）、入れ替えられる枠を持ち、ファイルは
  持たない（他の部品を参照するだけ）。普通の部品と同じ tag → 公開 → 署名 → 取り消しの道に乗る。
- **ダウンロード** = サーバーの ZIP（ファイルと `agent.lock.json`）と `gstn agent install|export` の両方。どちらも `forge-agent`
  の同じ compile を使い、install は書く前に必ず verify し、lock が管理していないファイルは上書きしない。
- **マイモデル** = DB の追記だけの表（`agent_models`、`agent_model_versions`: 選んだ部品の完全な版の固定と lock の要約）。
- コミュニティの部品の slug は名前空間つき（`@user/name`）。他人の名前空間は 404。

### 10.3 段階

| 段階 | 内容 |
|---|---|
| B0 | ADR-0032 Amendment（段は署名の対象、`kind = base`、名前空間つきの slug）、評価の eval（コミュニティの部品の exec 宣言、段の書き換え） |
| B1 | `forge-agent`（純粋）: base の manifest、段、ベース + 入れ替えからの compile、export の並び。`FG-AGENT-0018 CommunityCapabilityNotAllowed` |
| B2 | マイグレーション 1 本: `agent_parts.tier`・`owner_user_id`、`kind` に `base`、`agent_models`・`agent_model_versions`（追記だけ） |
| B3 | 権限: `AgentPartPublishCommunity`、`AgentPartRevokeCommunity`、プロジェクトなしの `AgentBuilderPreview`、`AgentModelRead/List/Export`、`AgentModelSave/Archive`（人だけ）、`AgentModelApply`。表の allow / deny |
| B4 | コミュニティの公開とベースの公開（`forge-marketplace`、`gstn part publish --community`）、runbook `agent-supply-chain` |
| B5 | ビルダー API、マイモデル、ZIP、`gstn agent install|export`。`FG-AGENT-0019 InstallTargetConflict` |
| B6 | 画面（ビルダー、マイモデル、「公式 / 未審査」の印、公開の段）と i18n（ja / en / id）、Playwright の journey |
| B7 | 公式のベース `claude-code-v2-standard`・`claude-code-tmux-standard`、未審査の部品を含む MR の帯と自動マージの例外の除外 |

## 11. 改訂（2026-12-07）— 作者 UI・B5〜B7 の実装計画

利用者の依頼（2026-12-07）: Claude Code からは最後の 1 クリックだけ人が押す形で公開でき、壊す指示は自動で断る（`feat/cross-community-publish-from-claude`）。
Claude も git も使わない人もブラウザだけで公開できるようにし、計画のビルダー（B5〜B7）を続ける。§11.8 の問いは推奨どおりで進める（利用者は「計画して進めて」と依頼）。

### 11.0 前提の点検（main cedb4325）

- 公開は「本人が push したタグ」から、本人の web セッションだけ（`community.rs`、push した人は監査 `repository.pushed`）。
- `file_commit` は 1 ファイルだけ。`forge_git::refs::update_refs` は `update-ref --stdin` の 1 トランザクション。タグのオブジェクトを作る関数はまだ無い。
- 個人のリポジトリを自動で作る前例は `<user>/notes`（`PersonalNotesCreate`、private）。
- 無いもの: `agent_models`・`agent_model_versions`、`AgentBuilderPreview`・`AgentModel*`、`FG-AGENT-0019` 以降、`gstn agent install|export`、`/-/marketplace/builder`。
- **今ある穴（HIGH）**: `forge-checks/src/risk.rs` の `locked_agent_config` は `LockVerdict::Verified { custom: 0 }` で自動マージの止めを外し、部品の段を見ない。
  未審査の部品を含む lock にも自動マージの例外が当たる（§10.1 の 4 に反する）。
- ベースの元の 2 リポジトリの `marketplace/` は古い形の `part.json` だけ（A6 の `gstn part import --format marketplace` で変換する）。

### 11.1 P0 `fix/core-agent-lock-community-no-exception`（P1 より先）

`LockVerdict::Verified` に `community: usize`。`community > 0` なら `agent_config` の止めを残す。
テスト `community_part_lock_keeps_agent_config_stop`・`official_only_lock_still_lifts_stop`。

### 11.2 P1 ブラウザで部品を作る `feat/cross-marketplace-part-authoring`

- 画面「部品を作る」: 種類（skill / command / agent / rule）・名前・説明・本文。front matter はサーバーが狭い文法で作る。入力中に確かめる。
  「編集」は最新の版を読み込み、版を上げて公開。
- API: `POST /api/v1/community-parts/drafts/check`（書かない）、`POST /api/v1/community-parts/{user}/{name}/author`（公開）。
  git に書く前に、公開と同じ判定（`scan`・`check_tier`・`check_tier_content`・壊す指示）を全部終える。
- 公開の順（`forge-marketplace/src/authoring.rs`）: `<login>/agent-parts`（private）が無ければ作る → 一時インデックスで複数ファイルのコミット →
  `git mktag` で注釈つきタグ（作者・tagger は本人）→ `authorize_ref_updates` の後、`update_refs` 1 回で `main` の CAS とタグの create →
  `record_applied`（push した人 = 本人）→ 既存の `publish_community`。
- 失敗: git まではトランザクションで何も残らない。記録・公開で失敗したらタグは消さず FG-AGENT-0021（やり直しで続きだけ）。
- コード: 新 0020 `PartAuthoringRepoUnavailable`、0021 `PartAuthoringPublishIncomplete`（runbook `agent-part-authoring.md`）。既存 0001・0012・0018・FG-WEB-0010。
- 権限: `AgentPartAuthorCheck`（サインインした人とトークン）、`AgentPartAuthorPublish`（本人・人・web セッションだけ。エージェント・PAT・ボットは 403、
  他人の名前空間は管理者も 404）。回数の制限: check 60/分、公開 10/時。
- 評価: `security-reviewer`、`git-protocol-reviewer`。

### 11.3 P2 B5 `feat/cross-agent-models-export`

- migration（追記だけ）: `agent_models`（`archived_at` だけ変えられる）、`agent_model_versions`（版を全部固定した `selection`、`lock_digest`。UPDATE / DELETE を断る）。
- API: `POST /api/v1/agent-builder/preview`・`export.zip`、`/api/v1/user/agent-models[...]`（保存・版・ZIP・適用）。ZIP は決まったバイト列（`zip` クレートは `cargo deny`・`audit` の後）。
- gstn: `gstn agent export`、`gstn agent install --model|--zip`（書く前に `verify_lock`。lock の管理外のファイルとぶつかれば 1 バイトも書かず FG-AGENT-0022）。
- コード: 0022 `InstallTargetConflict`（0019 は `PartTagMoved` が使った）、0023 `AgentModelVersionConflict`。
- 権限: `AgentBuilderPreview`（サインインした全員）、`AgentModelRead/List/Export`（持ち主だけ、管理者も 404）、`AgentModelSave/Archive`（持ち主の人）、
  `AgentModelApply`（読めて、そのプロジェクトで `AgentBuilderCompile`）。
- 評価: `database-reviewer`、`security-reviewer`。
- **済み（2026-12-07、ADR-0032 Amendment 2026-12-07 P2）**。`zip` クレートは足さず、forge-agent に決まったバイト列の格納 ZIP の
  読み書き（CRC32 も自前）を書いた（依存なし・`cargo deny`・`audit` の対象外）。ベースはサーバーで解決するため、ベースの版の
  `manifest` に `adapter`・`parts`・`slots` を保存する（それより前に公開したベースは `base_spec_missing`、公開し直す）。

### 11.4 P3 B6 画面 `feat/ui-marketplace-builder-models`

`/-/marketplace/builder`（ベース → 枠の入れ替え → 差分と能力の印 → 保存・ZIP・適用の MR）、`/-/marketplace/models`、プロジェクト設定の「エージェント」はマイモデルからの適用に。
「公式 / 未審査」の印。Playwright `builder-journey.spec.ts`・`part-authoring.spec.ts`。評価: `design-reviewer`、`a11y-architect`。
- **済み（2026-12-08）**。画面の住所は作者の画面と同じく `-/` の下: `/-/marketplace/-/builder`（`?base=<slug@版>`・`?model=<id>&version=<n>`）と
  `/-/marketplace/-/models`（`/-/marketplace/{slug}` の部品名に隠されないため。forge-web の SPA の殻の経路 `MARKETPLACE_BUILDER_PAGE`・
  `MARKETPLACE_MODELS_PAGE`）。ビルダーは 1. ベース → 2. 枠ごとの入れ替え（任意の枠は空にできる）と追加 → 3. 確かめる（preview、何も書かない）
  → 4. マイモデルに保存（新しいモデル / 開いた版の次の版、`expected_version` で競合は 409 FG-AGENT-0023 の文）・ZIP・保存した版の
  プロジェクトへの適用（ボットの MR）。結果には部品ごとの「公式 / 未審査」・能力の印・ベースからの差分・権限を広げる部品の行・未審査を含むときの
  「自動ではマージされない」の行。マイモデルは使えるものとアーカイブ済みを分け、アーカイブは確認のダイアログの後。プロジェクト設定の
  「エージェント」に「マイモデルから適用」とビルダーへのリンク（今の生成の流れはそのまま）。部品の一覧・部品のページ・ビルダーの選択肢に
  「公式 / 未審査」の印（build の部品は段を持たないので slug の `@` で判別）。Playwright は今の形（`@playwright/test` ではなく
  `scripts/journey-*.mjs` の stand-in）に合わせて `npm run journey:builder`・`npm run journey:author`（`web/scripts/journey-builder.mjs`・
  `journey-part-authoring.mjs`、共通の fake は `journey-agent-fake.mjs`）。

### 11.5 P4 B7 `feat/cross-marketplace-official-bases`

公式ベース `claude-code-v2-standard`・`claude-code-tmux-standard`（`kind = base`、公式の 2 人承認。中の部品の種まきが前提）、MR と lock の「未審査の部品を含む」の帯、
管理者の全体禁止 `AgentCommunityPolicySet`（人・セッション、監査。禁止中は新 0024 `CommunityPartsDisabled`。doctor `agent.community_policy`）。
評価: `security-reviewer`、`authz-matrix-auditor`。
- **実装済み（2026-12-08、ADR-0032 Amendment 2026-12-08 P4）**。コードは 0024 ではなく **FG-AGENT-0026**（0024・0025 は既に使用）。
  全体禁止（`AgentCommunityPolicyRead`・`Set`、`forge.agent_community_policy_changes` 追記だけ・監査、管理の画面の切り替えと影響を出す確認）、
  禁止中の公開・作成・ビルダー（preview・保存・適用・ZIP）・未審査のベースの拒否と `forge/agent-lock` の失敗、doctor `agent.community_policy`、
  MR（`GET …/merge-requests/{iid}/agent-lock`）とプロジェクトの「エージェント」（`updates.locked_community`）の帯、公式ベース 2 つの元
  （`ops/agent-parts/bases/`）とその検査のテスト、Runbook `agent-supply-chain` の公開の手順。**残り（人）**: 中の部品の種まきとベース 2 つの
  公開（2 人の承認）。

### 11.6 決めたこと（推奨どおり、2026-12-07）

1. P0 を先にする。2. `<login>/agent-parts` は private。3. 個人リポジトリの main に直接コミット。4. lock にベースは記録しない（マイモデルの版が持つ）。
5. 全体禁止のとき既存の lock は `forge/agent-lock` を赤。6. 中身の無いベースはフックの試験なしで公開。7. `.`・`_` を含むログイン名は当面作者 UI の外。
