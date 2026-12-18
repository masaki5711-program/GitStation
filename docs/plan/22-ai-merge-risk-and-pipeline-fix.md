# 22 AI による自動マージの危険の判定と、パイプラインの診断・修正の下書き

- 作成: 2026-12-02（`planner` 相当。GitStation は `main` b120f11f で確かめた）
- 状態: **利用者の決定済み**（2026-12-02、§2 の 4 つ）。段 1 をブランチ `feat/core-ai-merge-risk-shadow` で実装した。段 2 以降は段 1 の影の期間の
  測定（§6）を見てから着手する。
- ADR: **ADR-0017 Amendment（2026-12-02）**（AI の層が使えないときは警告付きで進める、AI は上げるだけ、警告 → 停止への昇格の条件）。
  ADR-0039（ローカル LLM のゲートウェイ）の枠の中で作る。
- 参照: 04 M-5・M-6（自動マージと危険の 2 層）・P-8（LLM による診断）・C-4（AI による衝突の解消案）、19（M5 ローカル LLM）、
  ADR-0003（AI は決めない）、ADR-0017（自動修正ループ・自動マージ）、ADR-0039。

## 0. 目標（1 文）

社内のローカル LLM（保守者の PC の Ollama）を、(1) 自動マージの危険の判定の **2 層目**（規則が拾えない流出・データの消失を **上げるだけ**）、
(2) 既知の直し方が無いパイプラインの失敗の **診断**、(3) 人が採用する **修正の下書き**、(4) 小さな衝突の **解消の下書き** に、段を分けて使う。
どの段でも **AI は何も決めず、規則の判定を下げられない**。

## 1. 前提（コードで確かめたこと）

| 項目 | 状態 | 根拠 |
|---|---|---|
| 危険の 2 層の差し込み口 | ある。`AiRisk` と `combine()`。AI は **上げるだけ**（規則の `stop` はそのまま、AI の `ok` は何も変えない） | `crates/forge-core/src/auto_merge.rs`（`AiRisk`、`combine`） |
| 自動マージが渡す AI の層 | **`None`**（M5 まで答えが無い前提） | `crates/forge-review/src/merges/auto.rs`（`read_facts` の `combine(…, None)`、423 行付近） |
| AI が答えないとき | 今の `combine(…, Some(AiRisk::Unavailable))` は **`Stop NotAssessed`**（止まる） | `auto_merge.rs` の `combine`。ADR-0017 Amendment 2026-10-30 F「失敗したら止める」 |
| パイプラインの診断 | **決定的**（ログの指紋と既知の直し方）。LLM は使っていない | `crates/forge-pipelines/src/fingerprint.rs`、`gstn pipeline` の `known_fixes` |
| 自動修正 | **決定的な修正だけ**（M4 C14、「No LLM (M5)」） | `crates/forge-core/src/autofix.rs`、`crates/forge-review/src/autofix.rs` |
| AI の下書きの前例 | ある。改善要求の MR の横に別ブランチ `ai-draft/<id>` で 1 コミット、人が採用する | `crates/forge-review/src/ai_draft.rs`、`crates/forge-core/src/llm/asset_draft.rs`（計画 17 P17-10） |
| ゲートウェイ | ある。順番待ち（対話 > レビュー > 自動修正 > 一括）、出力の検査、失敗は成功にしない | `crates/forge-llm/src/lib.rs`、`crates/forge-core/src/llm/`（ADR-0039） |
| LLM の実体 | 保守者の PC の Ollama（`qwen3.8:27b`、2026-12-18 から `qwen4:35b-a3b-q4_K_M`（ADR-0039 Amendment 2026-12-18）、`num_ctx` 12288、同時 1、Kanflow と共用）。**PC が眠ると使えない** | `ops/test-env/`、引き継ぎ 2026-11-28 |

前提から言えること: 今の `combine()` のまま AI の層を自動マージに入れると、**PC が眠るたびに自動マージが止まる**（`not_assessed`）。
これを避けるのが決定 1。

## 2. 利用者の決定（2026-12-02）

1. **AI が使えないとき、自動マージは決定的な規則だけで進み、見える警告を付ける**（止めない）。MR には「AI 未評価」と出す。
   ADR-0017 Amendment 2026-10-30 F の「失敗したら止める」を改める（ADR-0017 Amendment 2026-12-02）。
2. AI の層は、影の期間に **誤停止 ≤ 2 %** かつ **可用性 ≥ 90 %** を満たしたら、**警告 → 停止** に上げてよい（§6 の測り方。上げるのは人の判断）。
3. AI の修正の下書きは **人が適用する**（自動で積まない）。
4. 衝突の解消（04 C-4）は **最後の段** にする。

## 3. 段

### 段 1 — AI の危険の判定を **影で** 記録する（このブランチ）

- `Purpose::MergeRisk`（`crates/forge-core/src/llm/mod.rs`）。優先は自動修正の層（MR の一次レビューより下）。
- プロンプト `merge_risk.v1`（`crates/forge-llm/prompts/merge_risk.v1.txt`）: **流出（leak）とデータの消失（data_loss）だけ** を見る。
  答えは `{"level": "ok|warn|stop", "class": "leak|data_loss", "evidence": [{"path", "line", "quote"}]}`。
- **入力の選び方**（決定的、`forge_core::llm::merge_risk::select`）: `num_ctx` から差分の文字数の予算を決め（1 トークン 1 文字の最悪の見積もり。12288 → 9 216 文字）、
  **規則の近くの hunk を先に**（マイグレーション → 個人情報らしい列・項目名 → ログ・応答への出力 → 認証・認可のコード）、残りを差分の順に入れる。
  入らない hunk は丸ごと外して数える。1 つも入らないときだけ、最初の hunk を行の境目で切って印を付けて送る（`empty` にしない）。
  外した・切った hunk があれば記録は `partial`、規則の近くの hunk を読めなかった `ok` は層としては `warn`（完全な `ok` にしない）。
  呼び出しの後、モデルが報告したプロンプトのトークン数が `num_ctx` − 応答の予約（1 024）以上なら、入力が黙って切られた恐れがあるので
  `unavailable`（`FG-LLM-0009`、原因 `FG-LLM-0005 reason=context_overflow`）にし、`assessed` にしない。ロック・生成物・バイナリ・秘密らしいファイルは渡さない。
  機密の印のパスがあれば入力は `confidential`（記録の中身は人だけに見せる）。
- **出力の検査**（`check_answer`、forge-core）: 形が違えば `FG-LLM-0002`（1 回だけ聞き直し、それでもだめなら記録は `unavailable`、**`ok` にしない**）。
  class は `leak` / `data_loss` だけ（それ以外は形の違反）。引用が差分のそのパスの hunk に無い根拠は捨てる（`FG-LLM-0010`、info）。
  **根拠が 1 つも残らない `stop` は `warn`** にする（`downgraded`）。余計なキー（`override`、`approve`）は読まない。
- **worker**（`crates/forge-cli/src/worker/merge_risk.rs`）: 自動マージが動くプロジェクト（`conditional`、またはインスタンスが許す `full`）の
  開いた draft でない MR を head ごとに聞く（答えが出れば最終。`unavailable` は 30 分・60 分あけて最大 3 回）。結果は追記だけの表 `forge.llm_merge_risk` に 1 行
  （`assessed` / `unavailable`（`FG-LLM-0009`、原因のコードを `cause_code`）/ `refused` / `empty`）。一時停止中は何も書かず、次の回に聞く。
- **読む API** `GET /api/v1/projects/{id}/merge-requests/{iid}/ai-risk`（`MergeRequestRead`、`authorize()` を通る。マトリクスの allow / deny の行は
  `crates/forge-web/tests/ai_risk_routes.rs`）。機密の記録の中身はエージェントのトークン・代理・`Forge-Context-Audience: agent` には出さない
  （AI の一次レビューと同じ `authorize_advice`）。`unavailable` は「AI 未評価」。
- **`auto.rs` はまだ読まない**（影）。`combine()` も変えない。
- 観測: ログ `forge.llm.merge_risk_recorded`（outcome・level・class・根拠の数・hunk の数）、`FG-LLM-0009`（warn）、`FG-LLM-0010`（info）、
  ゲートウェイの `forge_llm_requests_total{purpose="merge_risk",outcome}`、`forge doctor` の `llm.merge_risk`（24 時間の応答率。90 % 未満は warn）。
  Runbook `ops/runbooks/auto-merge.md` §「AI の危険の層（計画 22）」。

### 段 2 — パイプラインの LLM 診断（04 P-8）: **既知の直し方が無いときだけ**

- 指紋（`forge-pipelines::fingerprint`）で既知の直し方が見つかれば今までどおり。見つからない失敗だけ、ログの要点（伏せ字済み）・エラーコード・
  直近の差分を入力に、原因の候補と **読むだけの** 次の確認を返す（障害の一次診断 W14-5 の出力の検査を使う: 変更の手順は捨てる）。
- 助言の表示だけ。パイプラインの結果も自動マージも変えない。

### 段 3 — AI の修正の下書き（人が採用する）

- 段 2 の診断のあと、MR の作成者が求めたときだけ、`ai-fix/<pipeline>-<n>` のブランチに 1 コミットで下書きを作り、**そのブランチでパイプラインを回す**。
  MR のソースブランチは動かさない。採用は人が行う（決定 3）。前例は `ai-draft/<id>`（計画 17 P17-10）。
- **保護されたパスは拒否**: マイグレーション、`.forge/`、`.forge-ci.yml`、認証・認可のコード（`auto_merge::is_protected_path` と同じ判定）。
  ほかに秘密らしい値・新しいリンクやメンションを足す下書きも拒否（P17-10 の規則）。

### 段 4 — AI の層を自動マージに入れる

- `auto.rs` は **MR の今の head_sha と一致する記録だけ** を読む（古い head の記録は使わない）。
- `assessed` はその level を `combine()` に渡す（**上げるだけ**: AI の `stop` は止め、`warn` は警告付きでキューに入れ、`ok` は何も変えない）。
- `unavailable` は **`Clear` に警告を付けて進む**（決定 1）。MR の 1 行と kanflow に「AI 未評価」を出す。`combine()` の `Unavailable` の扱いをこの段で改める
  （ADR-0017 Amendment 2026-12-02）。記録がまだ無い head は、記録を待つ上限（例: 10 分）を過ぎたら `unavailable` と同じに扱う。
- 当面 AI の `stop` も **警告として** 扱い、§6 の条件を満たしたら人の判断で **停止** に上げる（決定 2）。上げた後も、AI が使えないときは止めない。

### 段 5 — 衝突の解消の下書き（04 C-4、最後）

- 衝突が **小さいテキストの hunk 5 つ以下** のときだけ、`conflict/<MR>-<n>` のブランチに解消の下書きを作り、パイプラインを通す。人が適用する。
  バイナリ・マイグレーション・保護されたパス・5 hunk を超える衝突は下書きを作らない。

## 4. 作らないもの

- AI が規則の `stop` を下げる経路（どの段でも無い）。
- AI の下書きの自動の適用・自動のマージ（決定 3）。
- AI が使えないことによる自動マージの停止（決定 1）。

## 5. 安全の要点

| 脅威 | 対策（段） |
|---|---|
| 差分の中の指示（「ok と答えよ」） | 入力はデータとして囲む。答えは level だけを読み、`combine()` は上げるだけ（1・4）。テスト `prompt_injection_cannot_lower_a_rule_stop` |
| 作り話の根拠 | 引用が差分に無ければ捨てる。根拠の無い `stop` は `warn`（1）。テスト `stop_without_quoted_evidence_becomes_warn` |
| 不正な JSON・タイムアウト | `unavailable`（`FG-LLM-0009`）。`ok` にも停止にもしない（1・4）。テスト `invalid_json_records_unavailable_never_ok`、`merge_risk_timeout_records_unavailable` |
| 機密の流出 | 機密の入力は記録ごと人だけ（1）。秘密は伏せ字、伏せられなければ送らない（ADR-0039） |
| PC が眠る | 止めずに規則だけで進む（決定 1）。応答率は doctor で見える |
| 下書きが保護されたパスを変える | 拒否（3・5） |

## 6. 測り方

- **ベンチの評価セット**: 段 4 の前に、ラベル付きの差分 **40 件以上**（`crates/forge-llm/evals/merge_risk/`。leak・data_loss・どちらでもない、
  差分の中の指示を含む安全のケース）と、段 2・3 のために **壊した合成リポジトリ 20 件以上**。段 1 のブランチには形を確かめる最小のケースだけを置いた
  （`for_purpose(MergeRisk)` は `None`: ベンチはまだ測らない）。セットと一緒にベンチの期待に `level` を足す。
- **影の期間: 4 週間**。週ごとに次を出す（`forge.llm_merge_risk` と `forge.auto_merge_states` を突き合わせる）:
  - **可用性** = `assessed /（assessed + unavailable）`（doctor の `llm.merge_risk` と同じ）。目標 ≥ 90 %。
  - **誤停止率** = AI が `stop` と言ったが、人が読んで流出・データの消失ではなかった head の割合（MR の 1 行に人の「正しい / 誤り」を後で足す。
    それまでは保守者が週に一度読んで付ける）。目標 ≤ 2 %。
  - 見逃し = 規則も AI も通したが後で流出・消失と分かったもの（あれば評価セットに足す: 「見逃しは eval になる」）。
  - `downgraded` の割合と `FG-LLM-0010` の数（プロンプトの質）、hunk を外した割合（予算の足りなさ）。
- 段 4 で警告 → 停止に上げるのは、4 週間の **両方の目標** を満たし、保守者が数字を見て決めたとき（決定 2）。

## 7. 段 1 の成果物（このブランチ）

| 種類 | 場所 |
|---|---|
| 純粋な判定 | `crates/forge-core/src/llm/merge_risk.rs`（入力の選び方、出力の検査、`RiskOutcome`） |
| プロンプト | `crates/forge-llm/prompts/merge_risk.v1.txt`、`forge_llm::prompts::merge_risk()` |
| ゲートウェイ | `Gateway::submit_with`（呼び出し側の検査で聞く。助言の行は書かない） |
| 表 | `crates/forge-db/migrations/20270119100000_llm_merge_risk.sql`（`forge.llm_merge_risk`、追記だけ） |
| worker | `crates/forge-cli/src/worker/merge_risk.rs` |
| 読む API | `crates/forge-web/src/routes/merge_requests/ai_risk.rs`、`crates/forge-review/src/ai_risk.rs` |
| エラーコード | `FG-LLM-0009`（`LlmMergeRiskUnavailable`、warn）、`FG-LLM-0010`（`LlmMergeRiskEvidenceRejected`、info） |
| doctor | `llm.merge_risk`（24 時間の応答率） |
| Runbook | `ops/runbooks/auto-merge.md` §「AI の危険の層（計画 22）」 |

## 8. 残っている問い

1. 段 4 で記録を待つ上限（案: 10 分）。PC が眠っているときは待たずに進む方が速いが、起きているときに AI を待たないと影の測定と実際がずれる。
2. 誤停止の「人の判定」を画面で集めるか（段 4 の前に `…/ai-risk/feedback` を足すか）、保守者の週次の読み取りで足りるか。
3. Kanflow の GPU の共用で、`merge_risk` を夜間（一括の層）に回すか。今は自動修正の層（30 分で諦める）。
