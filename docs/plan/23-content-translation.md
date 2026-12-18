# 23 内容の翻訳 — MR・Wiki の文を、空いている GPU で裏で訳す

- 作成: 2026-12-03（`planner` の推奨をそのまま採用。GitStation は `main` 886150ae で確かめた）
- 状態: **利用者の決定済み**（2026-12-03、§2 の Q1〜Q6）。段 0〜5 をブランチ `feat/core-content-translation` で実装する。
  段 6（パイプラインの失敗の要約）は計画 22 の `PipelineDiagnosis` ができてから。
- ADR: **ADR-0039 Amendment（2026-12-03）**（`Idle` の段・昇格しない・空きの判定・占有の割合）と
  **ADR-0043 内容の翻訳**（訳の保存・表示・見える範囲）。
- 参照: 19（M5 ローカル LLM）、22（AI の危険の判定。`MergeRisk` の後に置く）、20（Wiki）、ADR-0039、ADR-0040、
  `crates/forge-llm/src/sched.rs`（今の順番待ち）。

## 0. 目標（1 文）

画面の言語（ja / en / id）を切り替えたら、**MR の題・説明・コメント**と **Wiki のページ**の本文もその言語で読めるようにする。
訳は社内の GPU（Ollama、Kanflow と共用）が**空いている時間だけ**、**少しずつ**作り、MR のレビュー・パイプラインの修正・
Kanflow の推論・ほかのアプリを決して待たせない。

## 1. 前提（コードで確かめたこと）

| 項目 | 状態 | 根拠 |
|---|---|---|
| 画面の文言 | i18n 済み（ja / en / id、鍵の数は同じ） | `web/src/i18n/*.json` |
| 内容（MR の題・説明・コメント、Wiki） | 書いた人の言語のまま | `forge.merge_requests`、`forge.discussion_notes`、Wiki は git の blob |
| ゲートウェイの段 | 対話 > レビュー > 自動修正 > 一括。10 分待つと 1 段上がる | `sched.rs`、`Priority::promoted` |
| Kanflow の空き | `ai-busy` の答えで Busy / Idle / Unreachable。**本番の Kanflow には `ai-busy` が無い（404）** | `kanflow.rs`、2026-12-03 の確認 |
| Ollama の読み込み | `/api/ps` を読める（`parse_loaded`） | `ollama.rs` |
| 監査・活動の文 | イベントの種類と ID から画面が組み立てる（LLM は不要） | `web/src/features/ActivityItem.tsx` |
| 生のログ（ジョブのログ） | 量が多く、訳すと誤りの手がかりを壊す | ADR-0029 |

## 2. 利用者の決定（2026-12-03）

| # | 問い | 決定 |
|---|---|---|
| Q1 | 訳の出し方 | **訳を既定で出す**。「原文 / 翻訳」の切り替えと「機械翻訳 (AI)」の印を必ず付ける |
| Q2 | 過去の分 | 開いている MR、30 日以内に更新された MR、すべての Wiki のページを裏で訳す（バックフィル） |
| Q3 | GPU の使い方 | 昼は 15 %、夜（20:00〜07:00、設定の時間帯）は 50 % まで。GPU の秒数で 1 日 2 時間まで |
| Q4 | 機密 | 機密の内容も訳す。訳の見える範囲は原文と同じ。エージェントのトークン・代理（act-as）には出さない（AI の一次レビューと同じ） |
| Q5 | Kanflow の空きが分からないとき | 本番の Kanflow に `ai-busy` が入るまで、**訳は夜の時間帯だけ**動く（404 / 届かない = 判断できない）。**2026-12-17 改め**: `llm.translate.daytime_without_gate = true` なら昼も、短い呼び出しと昼の占有の割合の内で動く（試験サーバーで有効、ADR-0043 Amendment 2026-12-17） |
| Q6 | 古い訳 | 原文が変わって 30 日たった訳（どこからも指されない訳）は消す |

## 3. 範囲

- **訳す**: MR の題・説明・コメント（段 3〜4）、Wiki のページ（見出しごとの節、段 5）、パイプラインの失敗の要約と誤りの行（段 6、将来）。
- **訳さない**: 生のログ、コード、差分、コミットのメッセージ、監査・活動の文（画面の i18n で済む）。
- **訳を使わない**: 訳はほかの LLM の入力・エージェントの判断・自動マージ・通知には**決して使わない**（原文だけが事実）。

## 4. 方式

### 4.1 段 `Idle`（ADR-0039 Amendment）

- 新しい段 `Idle` を一番下に置く（対話 > レビュー > 自動修正 > 一括 > **Idle**）。新しい目的 `Purpose::Translate` は `Idle` で始まり、
  **昇格しない**（`Priority::Idle.promoted() == Idle`）。レビューの取り置き（20 %）の計算にも入らない。
- 順番待ちの中の規則: `Idle` は**ほかに待っている依頼が無く、動いているものも無い**ときだけ始まる。
- 呼ぶ前の**空きの判定**（`forge_llm::idle`、すべて満たすときだけ 1 回呼ぶ）:
  1. ゲートウェイの列が空で、何も動いていない。
  2. Kanflow が `Idle`。`Busy` なら待つ。`Unreachable`・ゲート無し（404）は**夜の時間帯だけ**動く（Q5）。`daytime_without_gate = true` なら昼も動く（ほかの条件はそのまま）。
  3. 最後のほかの推論から `quiet_after`（120 秒）がたった。
  4. Ollama の `/api/ps` に設定のモデル（名前と digest）が**読み込まれている**。読み込みを起こさない（別のモデルが載っていたら待つ）。
     `num_ctx` とモデルは設定と同じものだけを送る。
  5. 前の `Idle` の呼び出しで、Ollama 側の待ち（こちらの経過 − Ollama の `total_duration`）が 2 秒未満、速さ（`eval_count` / `eval_duration`）が
     基準の 1/1.6 以上。外れたら「ほかの誰かが GPU を使っている」として待つ（指数で 30 分まで）。
  6. 占有の割合（昼 15 % / 夜 50 %）と 1 日の予算（GPU 2 時間）が残っている。
- 1 回の呼び出し: 入力 600 トークン以下（1 文字 = 1 トークンの控えめな見積もり、計画 22 と同じ）、`num_predict` 800 以下、時間切れ 25 秒（独立レビューで短くした）、
  再試行なし（不正な答えはその塊の失敗として後で再び）。呼び出しの後は `経過 × (100 / 割合 − 1)` 眠る（15 % なら 5.7 倍）。
  次の塊の前に判定をやり直す。時間切れが続けば 1 分 → 2 分 → … 30 分と間を空ける。
- 人が画面を開いて頼んだ訳（オンデマンド）はバックフィルより先に並ぶが、**同じ判定に従う**（優先度は上がらない）。

### 4.2 純粋な部分（`forge_core::llm::translate`）

- 言語の判定（決定的）: かな・漢字の割合で ja、ストップワードで id と en。短い・混ざった文は `unknown` → 訳さない。
  原文と同じ言語へは訳さない（`same_language`）。
- 塊に分ける: 見出しと段落で切り、上限（既定 600 文字）以下にまとめる。
- 守る部分の置き換え: コードブロック・インラインコード・URL・メンション（`@name`）・課題の参照（`#12`、`!3`）を `⟦P0⟧` のような印に替え、
  訳の後で戻す。
- 答えの検査: 印がちょうど 1 回ずつある、長さの比が範囲内（0.25〜4 倍）、新しい URL・メンションが無い、Markdown の構造（見出し・リスト・表の行・
  引用の数）が同じ。外れたら `FG-LLM-0011`（warn）でその塊は使わない。
- 入力の中の指示は**訳すだけで従わない**（プロンプトで言い、検査で印と構造を確かめる）。

### 4.3 保存（追記だけのマイグレーション）

- `forge.content_translations`: 塊の SHA-256・原文の言語・訳先の言語・プロンプトの版・モデルの digest・訳・入力の区分・作った時刻。
  一意は（塊, 訳先, 版, digest）。**同じ文は 1 回だけ訳す**（MR をまたいで使い回す）。
- `forge.translation_jobs`: 対象の種類・ID・欄・原文の SHA-256・訳先・由来（`on_demand` / `backfill`）・試行の数・次の試行の時刻・状態。
  **原文は持たず参照だけ**。worker は原文を読み直し、ハッシュが違えば仕事を捨てる（編集で自然に無効になる）。
- 掃除: 30 日どこからも使われていない訳（`last_used_at`）と終わった仕事を消す（Q6）。

### 4.4 設定 `llm.translate.*`

| 鍵 | 既定 | 意味 |
|---|---|---|
| `llm.translate.enabled` | `false` | `llm.enabled` と両方が true のときだけ worker が訳す |
| `llm.translate.languages` | `ja,en,id` | 訳先 |
| `llm.translate.chunk_chars` | 600 | 塊の上限（文字） |
| `llm.translate.num_predict` | 800 | 答えの上限（トークン） |
| `llm.translate.timeout_ms` | 25 000 | 1 回の呼び出し |
| `llm.translate.duty_day_percent` / `duty_night_percent` | 15 / 50 | 占有の割合 |
| `llm.translate.daytime_without_gate` | `false` | `true` なら Kanflow のゲートの設定が無いときも昼に動く（届かないときは昼は待つ）（ADR-0043 Amendment 2026-12-17） |
| `llm.translate.night_window` | `20:00-07:00` | 夜の時間帯（`maintenance.window_time_zone` の時刻） |
| `llm.translate.quiet_after_secs` | 120 | ほかの推論の後に空ける秒 |
| `llm.translate.daily_gpu_seconds` | 7 200 | 1 日の予算 |
| `llm.translate.slowdown_factor` | 1.6 | 基準よりこれだけ遅いと「ほかの利用者あり」 |
| `llm.translate.backfill_days` | 30 | バックフィルの MR の範囲 |

### 4.5 読みの経路と画面

- `GET /api/v1/projects/{id}/merge-requests/{iid}/translations?lang=en`（`MergeRequestRead`、MR と同じ読み手）。欄ごと（題・説明・各コメント）に
  `state`（`ready` / `pending` / `unavailable` / `same_language` / `skipped`（短い・混ざった文））・訳・原文の言語・モデル・版・時刻。機密の MR はエージェント・代理には
  `withheld`（AI の一次レビューと同じ）。
- `POST /api/v1/projects/{id}/merge-requests/{iid}/translations/requests`（新しい行為 `TranslationRequest`。人だけ、エージェントのトークンは 403、
  同じ欄は 1 つの仕事にまとまる = 冪等、1 人 1 分 30 回まで）。
- 計画の初版では `GET /api/v1/translations?subject=mr:{id}` としていたが、**認可の決定点を MR と同じローダーに載せるため**プロジェクトの下の経路にした
  （ADR-0043 §5）。Wiki は `…/projects/{wiki}/wiki/translations?path=&lang=`（`RepoRead`）。
- 画面: MR の画面は原文をすぐ出し、訳を後から読む。「原文 / 翻訳」の切り替え、「機械翻訳 (AI)」の印、`pending` の間は間を空けて読み直す
  （5 → 10 → 20 → 40 → 60 秒）。訳は原文と**同じ無害化した Markdown** で出し（生の HTML にしない）、メンションと閉じるキーワードは働かない
  （訳は通知・参照の処理を通らない）。

## 5. 段

| 段 | 中身 | 確かめ方 |
|---|---|---|
| P0 | この計画、ADR-0039 Amendment、ADR-0043 | 文書の確認 |
| P1 | `forge_core::llm::translate`（判定・塊・印・検査）、`Purpose::Translate`、`Priority::Idle`、`FG-LLM-0011` | 単体のテスト（判定・印・構造・注入） |
| P2 | 順番待ちの `Idle`、`forge_llm::idle`（空きの判定）、`Gateway::submit_idle`、`/api/ps` の digest、翻訳のベンチ（合成の ja / en / id 各 15） | Idle は昇格しない・列が空のときだけ・Kanflow・静けさ・Ollama の待ち・割合・予算・読み込み・時間切れ |
| P3 | マイグレーション、`forge_db::translate`、worker（MR）、`llm.translate.*`、doctor の行 `llm.translate`、runbook | ハッシュでの無効化・オンデマンドが先・掃除 |
| P4 | 経路 2 つ、`TranslationRequest` の matrix の行（allow と deny）、MR の画面 | 認可の行・機密の継承・HTML にしない・メンションが通知しない・i18n の鍵 |
| P5 | Wiki のページと文書（計画 13）。索引 `forge.search_entries` の先端の本文、文書は見出し 2 の節ごと、人の訳が勝つ、全件のバックフィル、数と単位の検査 | Wiki・文書の読み手と同じ・エージェントに機密を出さない・ハッシュでの無効化・大きすぎるものは `too_large`。**2026-12-18 に作った**（下の注 2） |
| P6 | パイプラインの失敗の要約（計画 22 の後） | 将来 |

注（2026-12-03、実装の後）: P0〜P4 をこのブランチで作った。P5（Wiki）は土台だけある — 仕事の種類 `wiki_page`
（対象は Wiki のプロジェクト、欄は `page:<path>`）、行為 `TranslationRequest` の `Resource::Project`（`RepoBrowse` と同じ読み手）、worker の
`Sources` の差し込み口（`DbSources::wiki`）、機密の区分の継承（`input_class`）。残り: Wiki の blob の読み（既定のブランチ、前付けを除く、
`classification: confidential` → 機密）、ページの一覧のバックフィル、`GET/POST …/projects/{wiki}/wiki/translations`、Wiki の画面の節ごとの表示。
次のブランチ `feat/core-wiki-translation` で作る。

注 2（2026-12-18、ADR-0043 Amendment 2026-12-18）: ブランチ `feat/core-wiki-doc-translation` で P5 を作った。原文は git の blob ではなく
知識の検索の索引（`forge.search_entries`、既定のブランチの先端、前付けを除く、区分は先端で fail closed）から読む。Wiki は `page:<path>`（ページ全体）、
文書は種類 `document`（マイグレーション `20270125100000_translation_documents`）で `doc:<id>#<n>`。経路は
`GET/POST …/projects/{wiki}/wiki/translations[/requests]` と `GET/POST …/documents/{doc_id}/machine-translation`（人の訳の `?lang=` はそのまま）。
すべてのページと文書をバックフィルする（印の表 `forge.translation_sources`）。60 000 文字を超える原文は `skipped` / `too_large`。
数と単位が変わった答えは使わない（`FG-LLM-0011 reason=numbers`）。

### 4.6 独立レビューで足したこと（2026-12-03）

- **機密の MR**: worker は MR の区分を AI の一次レビューと同じ読み込み（`ai_review::GitSource`、変更が機密のパスに触れる・印を読めない → 機密）で決め、
  仕事に記録する。エージェント・代理には `withheld`。
- **使い回しの神託を作らない**: 画面に `ready` を出すのは、その MR の **自分の仕事**が同じ原文のハッシュで `done` のときだけ。モデルと時刻も仕事のもの
  （ほかのプロジェクトの訳の時刻・モデルは出さない）。
- **区切りの注入**: 原文の中の `<<<SOURCE` / `SOURCE>>>` は守る部分（印）に替え、モデルには見せない。
- **短い呼び出しと横取り**: 既定は入力 600・`num_predict` 800・25 秒。`Idle` の呼び出しの最中にほかの段の依頼が来たら、その呼び出しを落とす
  （`forge.llm.idle_preempted`、Ollama への HTTP を切る。失敗ではなく、仕事はそのまま後で）。
- **同じ問いを繰り返さない**: 確認を通らなかった塊は半分ずつに割って聞き直し（30 秒後）、割れない・150 文字より小さくなるなら仕事を失敗にする。
- **保持**: 30 日を過ぎた `done` / `skipped` の仕事も消し、その後で使われない塊を消す（長く開いた MR は後でバックフィルが訳し直す）。
- **上限**: 依頼の数は `requested_at` で数え、1 回の POST で書く仕事は残りの枠まで（同じトランザクション、本人ごとの advisory lock）。
- **予算を読めないとき**: 今日の GPU の時間を読めなければコードつきで記録し、読めるまで呼び出しを始めない。

## 6. 運用

- `forge doctor` の行 `llm.translate`: 有効か、待ちの数と一番古い待ち、今日の予算の使用、最後に待った理由。
- runbook `ops/runbooks/llm-translation.md`。試験サーバー（`ops/gitlab-trial/forge.toml`）は `enabled = false` で置き、レビューの後に利用者が有効にする。

## 7. まだ決めていないこと

- 訳先にほかの言語を足すとき（画面の i18n が先）。
- 訳の品質の評価（ベンチは検査の通過率・速さだけを測る。人の評価は使い始めてから）。
