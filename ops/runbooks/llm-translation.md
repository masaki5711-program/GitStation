# Runbook: llm-translation（FG-LLM-0011。関連: FG-LLM-0001 / 0003 / 0004、FG-SYS-0002 `config_key=llm.translate.*`）

計画 23（ADR-0043、ADR-0039 Amendment 2026-12-03、ADR-0043 Amendment 2026-12-18）の内容の翻訳（MR の題・説明・コメント、Wiki のページ、文書（計画 13）の見出し 2 の節）が出ない・遅い・おかしいとき。
訳は `forge worker` の中の `translate` の仕事が、GPU が**空いているときだけ**段 `Idle` で少しずつ作る。**止まっても何も止まらない**
（画面は原文を出す。訳はマージ・通知・ほかの AI の判断に使わない）。

## Trigger

- `forge worker` のログ `forge.llm.request_finished`（warn）`error_code=FG-LLM-0011`（ゲートウェイが 1 回記録）と、同じ `request_id` の
  `forge.llm.translation_rejected`（info、対象 `subject_kind` / `subject_id` / `field` / `chunk_sha256`）: 答えが確認を通らなかった。`reason`
  （`placeholder_missing` / `structure` / `length_ratio` / `new_url` / `new_mention` / `new_reference` / `numbers`（数か単位が原文と違う） / `not_translated` / `not_json` …）
- `forge.llm.translate_held`（info、理由が変わったときだけ）: 待っている理由（下の表）
- `forge doctor` の `llm.translate`: `warn`（待ちが 24 時間を超えた・今日の予算を使い切った・失敗の仕事が増えた）
- 利用者の声: 「翻訳中のまま」「訳が変」

## Impact

- 訳が出ない・遅い: 画面は原文を出し「翻訳中」と言う。**業務は止まらない**。SEV4。
- 訳が誤っている: 「機械翻訳 (AI)」の印と「原文」への切り替えが常にある。誤訳で判断した事故が起きたら SEV3（ADR-0043 §4 の再確認）。

## 設定（`[llm.translate]`、環境変数は `FORGE_LLM_TRANSLATE_…`）

`enabled`（既定 `false`。`llm.enabled` と両方 true で動く）、`languages`（`ja,en,id`）、`chunk_chars`（600）、`num_predict`（800）、
`timeout_ms`（25 000）、`duty_day_percent` / `duty_night_percent`（15 / 50）、`daytime_without_gate`（`false`。`true` なら Kanflow のゲートの設定が無いときも昼に動く（届かないときは昼は待つ））、`night_window`（`20:00-07:00`、`maintenance.window_time_zone` の時刻）、
`quiet_after_secs`（120）、`daily_gpu_seconds`（7 200）、`slowdown_factor`（1.6）、`backfill_days`（30）。
翻訳は `[llm]` のモデル・`num_ctx`・`keep_alive` をそのまま使う（別の値を持たない。ほかのアプリと揃え、読み込み直しを起こさない）。

## 有効にする（人の承認の後）

1. `[llm.translate] enabled = true`（`llm.enabled` も true）。Kanflow に `ai-busy` が無く昼も動かすなら `daytime_without_gate = true`。
   GPU をほかのアプリと分け合うなら呼び出しを短く（`chunk_chars` / `num_predict` / `timeout_ms` を下げる）。
2. worker を再起動し、`forge doctor` の `llm.translate` が `enabled; …` を出し、`without a Kanflow gate: day and night`（または `night only`）が設定どおりか見る。
3. 記録: **試験サーバーは 2026-12-17、利用者の決定で有効にした**（この PC の Ollama、`[llm]` と同じモデル・`num_ctx` 12288・`keep_alive` 168h、
   `daytime_without_gate = true`、`chunk_chars` 400・`num_predict` 600・`timeout_ms` 20 000・`quiet_after_secs` 30・占有 昼 15 % / 夜 50 %。ADR-0043 Amendment 2026-12-17）。

## 待つ理由（`llm.translate` の `last hold`）

| 理由 | 意味 | 普通か |
|---|---|---|
| `queue_busy` | ゲートウェイにほかの依頼が待っている・動いている | 普通（レビュー・修正が先） |
| `kanflow_busy` | Kanflow の利用者が GPU を待っている | 普通 |
| `daytime_without_gate` | Kanflow の `ai-busy` が無い（404）・届かない。昼は動かない（ゲートの設定が無いときは `daytime_without_gate = false` の場合だけ。設定してあって届かない・404 なら昼はいつも待つ） | 本番の Kanflow に `ai-busy` が入るまでは普通（Q5）。昼も動かすなら設定を `true` に |
| `quiet` | ほかの推論の直後（`quiet_after_secs`） | 普通 |
| `model_not_loaded` | `/api/ps` に設定のモデル（同じ digest）が無い。**読み込みを起こさない** | 普通（ほかのアプリが別のモデルを使っている）。続くなら Diagnose 2 |
| `gpu_contended` | 前の呼び出しで Ollama の待ちが 2 秒以上、または速さが基準の 1/1.6 未満 | 普通（ほかの誰かが使っている）。間を空けて最大 30 分 |
| `duty` | 占有の割合（昼 15 %・夜 50 %）を守るための休み | 普通 |
| `budget` | 今日の GPU の予算（既定 2 時間）を使い切った | 普通。毎日なら予算を見直す |
| `backoff` | 時間切れが続いた（1 分から倍々に 30 分） | 続くなら runbook `llm-gateway` |
| `paused` / `stopped` | ゲートウェイの一時停止・digest の不一致 | runbook `llm-gateway` / `llm-model-update` |

## Diagnose（読むだけ）

1. `forge doctor` の `llm.translate`: 有効か、待ちの数（種類ごと `mr N / wiki N / documents N`）と一番古い待ち、今日の予算、最後に待った理由。
   Wiki・文書の待ちだけが減らないなら、索引（runbook `search-index`）が止まっていないか見る（原文は `forge.search_entries` から読む）。
2. 仕事の状態: `SELECT state, origin, count(*), min(created_at) FROM forge.translation_jobs GROUP BY 1, 2;`
   失敗の内訳: `SELECT last_error, count(*) FROM forge.translation_jobs WHERE state = 'failed' GROUP BY 1;`
3. 確認を通らない答え: worker のログ `forge.llm.translation_rejected` を `reason` と `prompt_version` で数える。プロンプトやモデルを替えた後に
   増えたら、その変更のせい。
4. Wiki・文書のバックフィルの進み: `SELECT subject_kind, count(*), max(seen_indexed_at) FROM forge.translation_sources GROUP BY 1;`
   大きすぎて訳さないもの（画面は「長すぎるため機械翻訳しません」）: `SELECT count(*) FROM forge.translation_jobs WHERE subject_kind = 'document' AND state = 'skipped';`
   （60 000 文字を超える・索引で切り詰めた原文。普通。訳したいなら文書を分ける）
5. 訳の保存: `SELECT target_lang, prompt_version, count(*) FROM forge.content_translations GROUP BY 1, 2;`（本文は読まない）。

## Mitigate（変更は人の承認の後）

- 止めたい: 設定 `llm.translate.enabled = false` にして worker を再起動（訳はそのまま残り、画面は残った訳を出し続ける）。
- 確認を通らない答えが増えた: プロンプトかモデルを戻す（runbook `llm-advice-quality` の「戻す」）、翻訳のベンチ（`crates/forge-llm/translate-bench/`）を回す。
- 予算が毎日足りない: `daily_gpu_seconds` を上げる前に、Kanflow・ほかのアプリの利用者に影響が無いか（`gpu_contended` の頻度）を確かめる。

## Verify

- `forge doctor` の `llm.translate` が `ok`、待ちの数が減っていく。
- MR・Wiki・文書の画面で言語を切り替え、「機械翻訳 (AI)」の印の付いた訳が出る（原文への切り替えができる）。

## 記録

- 事故（誤訳で判断した等）は `ops/incidents/` に残し、ベンチの見本（合成）に足す。
